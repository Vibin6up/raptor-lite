//! A Core `wallet.dat` file becomes an import (card P7-W1b; v1.1 — plain
//! wallets only, encrypted files are refused for the next card).
//!
//! Pure conversion — whole file in, values out. No file access, no network,
//! no dependency added. The file is untrusted input: every read is a
//! bounds-checked slice and every malformed record yields a typed
//! [`ImportError`] — never a panic (AGENTS rule 5/8).
//!
//! ## What this file does
//!
//! [`parse_wallet_dat`] reads the `main` sub-database with the bdb reader
//! and classifies every record by its compact-size-prefixed type string
//! (Core's `DBKeys`, walletdb.cpp:27-55). Records this importer turns into
//! data — `key`, `keymeta`, `hdchain`, `hdpubkey`, `cscript`, `name`,
//! `purpose`, `bestblock`/`bestblock_nomerkle`, `minversion`, `defaultkey`,
//! `watchmeta` — are parsed; the rest of Core's list (`pool`, `tx`,
//! `aentry`, `cj_salt`, `ps_salt`, `destdata`, `flags`, `g_object`,
//! `orderposnext`, `version`) is counted and skipped; a type that is not
//! on Core's list at all is counted and never an error.
//!
//! ## Refusals
//!
//! Each refusal is its own typed error; none carries file content:
//!
//! - a `minversion` above `FEATURE_LATEST` (120200) — Core checks this
//!   before its record loop (LoadWallet, walletdb.cpp:626-631) and returns
//!   `TOO_NEW`; checked first here as well;
//! - an encrypted wallet — an `mkey`, `ckey` or `chdchain` record present
//!   ([`ImportError::Encrypted`]; the next card opens those);
//! - both plain `key` and `ckey` records ([`ImportError::MixedKeyCkey`] —
//!   checked before the encrypted case so the more specific diagnosis wins);
//! - any `wkey` record ([`ImportError::Wkey`]; Core actually warns and
//!   continues — this importer refuses, per the card);
//! - a `key` record whose private key will not parse
//!   ([`ImportError::KeyCorrupt`]), whose derived public key does not match
//!   the stored one ([`ImportError::KeyPubkeyMismatch`] — the point is
//!   always derived and compared, also when the stored hash is present), or
//!   whose stored 32-byte hash does not equal `Hash(pubkey || privkey)`
//!   ([`ImportError::KeyHashMismatch`]) — Core calls all three CORRUPT;
//! - a damaged `hdchain` ([`ImportError::HdCorrupt`]: wrong version, seed
//!   that does not match its stored id, or truncated value) — Core calls
//!   `hdchain` a key type (IsKeyType, walletdb.cpp:614-618) and aborts;
//! - a needed record with a broken shape (`minversion` not 4 bytes,
//!   `cscript` whose script does not sit under its stored hash, a
//!   `defaultkey` whose public key will not parse, a `flags` record that is
//!   not 8 bytes) — [`ImportError::MalformedRecord`]. Core treats
//!   `defaultkey` as fatal too (walletdb.cpp:464-473) and maps `flags`
//!   failures to `TOO_NEW`; refusing with the specific reason is the
//!   stricter reading.
//!
//! Records the importer discards are never refused for breakage (Core
//! warns and continues for them): a broken `keymeta` simply means the key
//! has no metadata (time 1 = unknown), a broken `hdpubkey` is excluded from
//! the HD check, a broken `watchmeta` means the script has no time.
//!
//! ## Keys
//!
//! The scalar comes out of the CPrivKey DER (the 214-byte compressed and
//! 279-byte uncompressed forms, key.h COMPRESSED_SIZE / SIZE): at offset
//! `3 + lenform` the body is `0x02 0x01 0x01 0x04 <oslen> <octets>`, the
//! octets left-padded back to 32 bytes (W0 P2). Compression follows the
//! record's public-key header (02/03 = compressed, 04 = uncompressed).
//! The result is the same [`DumpKey`] a dump file gives — WIF, time from
//! `keymeta` (1 when absent, as Core's `nTimeFirstKey` "unknown"), address
//! computed, marker and label from the compact-prefixed `name`/`purpose`
//! records (both halves are `<len><bytes>`, walletdb.cpp:219-228; a
//! broken prefix just leaves the entry unmarked), `hdkeypath` from the
//! key-origin path when `has_key_origin` — so the shared ingest half
//! (`dumpwallet::import_file`) stays exactly as it is.
//!
//! **Why `pool` keys are not needed (W0 P7):** a pool record only says
//! "this pre-generated key is reserved at index N"; every pool key also
//! exists as an ordinary `key` record (Core writes both on key generation).
//! The shared ingest ingests every key the restored mnemonic does not
//! provably cover — reserve-marked keys included, exactly like the dump
//! path — so the reservation adds no key and no address. The record is
//! counted and skipped.
//!
//! ## HD
//!
//! In a plain wallet an `hdchain` record stores the BIP39 words, the
//! passphrase and the 64-byte seed it derives. The importer turns it into
//! an [`HdSection`] — and lets `import_file`'s cross-checks run — only if
//! both hold: (A) the words + passphrase reproduce the stored seed byte
//! for byte, and (B) the seed-derived public key of at least one
//! first-account `hdpubkey` or `key` record matches a stored public key.
//! Otherwise the keys are imported singly (the section stays `None`) and
//! the result says so with a warning line.
//!
//! ## Birthday
//!
//! The earliest `keymeta` time above 1 (1 = unknown, as Core) drives the
//! birthday through the shared `birthday_from_times`; a key WITHOUT
//! `keymeta` makes the birthday unknown (full history) even when other
//! keys carry times (walletdb.cpp:712-715) — and with no such time the
//! result has none anyway. A `bestblock` record is a hint only (its tip
//! hash lands in the header; a block locator carries no height).
//!
//! ## Secrets
//!
//! Every secret rides in `Zeroizing` (`DumpKey.wif`, the section's
//! `passphrase`/`seed`, `Mnemonic` itself); no `Debug`, `Display` or error
//! text prints one, and nothing here logs (rule 8).

use std::collections::BTreeMap;

use zeroize::Zeroizing;

use crate::keys::{Keychain, Mnemonic};
use rl_primitives::address::{Address, wif_encode};
use rl_primitives::hash::{Hash160, Hash256, hash160, sha256d};
use rl_primitives::network::Params;
use secp256k1::{Secp256k1, SecretKey};

use super::bdb::read_main;
use super::dumpwallet::{
    DumpCounters, DumpFile, DumpHeader, DumpKey, DumpScript, HdSection, ImportResult, KeyMarker,
    LineCounts,
};
use super::errors::ImportError;

/// The newest feature this build knows — Core's `FEATURE_LATEST =
/// FEATURE_HD` (wallet.h:136). A `minversion` above it makes Core return
/// `TOO_NEW` before touching any record.
const FEATURE_LATEST: i32 = 120_200;

/// Serialized size of a compressed `CPrivKey` DER (key.h `COMPRESSED_SIZE`).
const PRIV_COMPRESSED: usize = 214;
/// Serialized size of an uncompressed `CPrivKey` DER (key.h `SIZE`).
const PRIV_UNCOMPRESSED: usize = 279;

/// Every type string Core's `DBKeys` namespace defines (walletdb.cpp:27-55).
/// Anything outside this list is an unknown record: counted, never an
/// error.
const KNOWN_TYPES: &[&str] = &[
    "aentry",
    "bestblock",
    "bestblock_nomerkle",
    "cj_salt",
    "ckey",
    "chdchain",
    "cscript",
    "defaultkey",
    "destdata",
    "flags",
    "g_object",
    "hdchain",
    "hdpubkey",
    "key",
    "keymeta",
    "mkey",
    "minversion",
    "name",
    "pool",
    "private_send_salt",
    "ps_salt",
    "purpose",
    "tx",
    "version",
    "watchmeta",
    "watchs",
    "wkey",
];

/// One classified record: its type string, the key bytes after the type
/// string, and the value.
#[derive(Debug)]
struct Rec<'a> {
    /// `true` when the type is not on Core's list (counted, skipped).
    unknown: bool,
    ty: &'a str,
    extra: &'a [u8],
    value: &'a [u8],
}

/// Key-creation metadata from a `keymeta` record (non-fatal to parse: a
/// broken record simply means the key has none).
#[derive(Debug, Clone)]
struct KeyMeta {
    /// `nCreateTime` (unix seconds; 0 = unknown in Core).
    time: i64,
    /// The key-origin path steps when `has_key_origin`, else `None`.
    origin: Option<Vec<u32>>,
}

/// A `name`/`purpose` record's value: Core keys them by address string,
/// which is already the map key here.
#[derive(Debug)]
struct NameRec {
    value: String,
}

/// The parsed `hdchain` value (a plain wallet's unencrypted form).
#[derive(Debug)]
struct HdChain {
    /// The stored seed (16..=64 bytes).
    seed: Zeroizing<Vec<u8>>,
    /// The BIP39 words (may be empty for legacy hdchains).
    mnemonic: Zeroizing<String>,
    /// The BIP39 passphrase (may be empty — Core's default).
    passphrase: Zeroizing<String>,
    /// `mapAccounts`: account index → (external counter, internal counter).
    accounts: BTreeMap<u32, (u32, u32)>,
}

/// A validated `hdpubkey` record (structural failures are non-fatal in
/// Core and such records are simply excluded).
#[derive(Debug)]
struct HdPubKey {
    pubkey: Vec<u8>,
    account: u32,
    change: u32,
    /// The key index — `CExtPubKey.nChild`.
    index: u32,
}

/// Why an `hdchain` was NOT turned into an [`HdSection`] (the result must
/// say the keys were imported singly — card point 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HdFallback {
    /// The record carried no mnemonic words.
    NoMnemonic,
    /// The words + passphrase do not reproduce the stored seed byte for
    /// byte.
    SeedMismatch,
    /// The seed is consistent, but no first-account `hdpubkey`/`key`
    /// record derives to a stored public key.
    NoMatchingKey,
}

/// Read a whole `wallet.dat` and classify its records into the same
/// [`DumpFile`] a dump file gives. Pure: no file access happens here.
pub fn parse_wallet_dat(bytes: &[u8], params: &Params) -> Result<DumpFile, ImportError> {
    let file = read_main(bytes)?;
    Ok(parse_records(&file.records, params)?.0)
}

/// The full `wallet.dat` import (plain wallets): parse, then run the
/// shared ingest half of every importer. The birthday's time set is every
/// keymeta time above 1 (1 = unknown, as Core); a `bestblock` record is a
/// hint only.
pub fn import_wallet_dat(bytes: &[u8], params: &Params) -> Result<ImportResult, ImportError> {
    let file = read_main(bytes)?;
    let (dump, fallback, keymeta_complete) = parse_records(&file.records, params)?;
    let mut times: Vec<i64> = dump
        .keys
        .iter()
        .map(|k| k.time)
        .filter(|&t| t > 1)
        .collect();
    // Finding F3 (walletdb.cpp:712-715): a key WITHOUT keymeta makes the
    // birthday unknown (full history) even when OTHER keys carry times —
    // missing metadata reads as "created before metadata existed". The
    // dump path has no such state (every dump key line carries its time),
    // so it keeps its earliest-time rule unchanged.
    if !keymeta_complete {
        times.clear();
    }
    let mut result = super::dumpwallet::import_file(&dump, params, &times)?;
    if let Some(reason) = fallback {
        let line = match reason {
            HdFallback::NoMnemonic => {
                "the HD chain in this wallet.dat carries no mnemonic words; its keys were imported singly"
            }
            HdFallback::SeedMismatch => {
                "the stored HD mnemonic does not reproduce the stored seed; its keys were imported singly"
            }
            HdFallback::NoMatchingKey => {
                "no stored key matches the HD chain in this wallet.dat; its keys were imported singly"
            }
        };
        result.warnings.push(line.to_string());
    }
    Ok(result)
}

/// Classify every record and build the [`DumpFile`] (plus the HD fallback
/// reason when an `hdchain` was present but could not be trusted). The
/// third element is `keymeta_complete`: false once any `key` record has
/// no `keymeta` (finding F3 — see `import_wallet_dat`).
///
/// Public within the crate so the tests can feed synthetic record lists
/// without synthesising a Berkeley DB file.
pub(crate) fn parse_records(
    records: &[(Vec<u8>, Zeroizing<Vec<u8>>)],
    params: &Params,
) -> Result<(DumpFile, Option<HdFallback>, bool), ImportError> {
    // ---- Pass 1: classify ------------------------------------------------
    let mut recs: Vec<Rec> = Vec::with_capacity(records.len());
    let mut unknown: u32 = 0;
    let mut skipped: BTreeMap<String, u32> = BTreeMap::new();
    for (key, value) in records {
        // The record key is <compact len><type string><rest>. A prefix
        // that claims more bytes than exist means the type cannot even be
        // read — Core's ReadKeyValue throws, treats the type as empty and
        // counts the record unknown; we do the same (never an error).
        let (ty, extra) = match split_type(key) {
            Some((ty, extra)) => (ty, extra),
            None => {
                unknown += 1;
                continue;
            }
        };
        let known = KNOWN_TYPES.contains(&ty);
        if !known {
            unknown += 1;
        } else {
            // The needed types are parsed in later passes; the counted
            // skips are tallied now (a needed type that is ALSO skipped
            // later — none by design — would be double-counted, so this
            // map is for the skip-list types only).
            match ty {
                "aentry" | "cj_salt" | "destdata" | "flags" | "g_object" | "orderposnext"
                | "pool" | "private_send_salt" | "ps_salt" | "tx" | "version" | "watchs" => {
                    *skipped.entry(ty.to_string()).or_insert(0) += 1;
                }
                _ => {}
            }
        }
        recs.push(Rec {
            unknown: !known,
            ty,
            extra,
            value: &value[..],
        });
    }

    // ---- Pass 2: refusals -------------------------------------------------
    // Order: minversion first (Core reads it before its record loop),
    // then wkey (an old record type that makes the file unreadable), then
    // the more specific mixed diagnosis, then the general encrypted one.
    let has = |t: &str| recs.iter().any(|r| r.ty == t && !r.unknown);
    if has("mkey") || has("ckey") || has("chdchain") {
        // The specific mixed case wins over the general encrypted one.
        if has("ckey") && has("key") {
            return Err(ImportError::MixedKeyCkey);
        }
        return Err(ImportError::Encrypted);
    }
    if has("wkey") {
        return Err(ImportError::Wkey);
    }
    if let Some(r) = recs.iter().find(|r| r.ty == "minversion" && !r.unknown) {
        let v = i32le(r.value).ok_or(ImportError::MalformedRecord {
            rtype: "minversion",
        })?;
        if v > FEATURE_LATEST {
            return Err(ImportError::TooNew {
                minversion: v,
                latest: FEATURE_LATEST,
            });
        }
    }

    // ---- Pass 3: the needed records ---------------------------------------
    // keymeta: pubkey bytes → metadata (non-fatal on breakage).
    let mut meta: BTreeMap<Vec<u8>, KeyMeta> = BTreeMap::new();
    for r in &recs {
        if r.ty == "keymeta"
            && !r.unknown
            && let Some(m) = parse_keymeta(r.value)
        {
            meta.insert(r.extra.to_vec(), m);
        }
    }

    // name / purpose: keyed by address string (walletdb.cpp:219-228).
    // Both halves are compact-prefixed — the key is `<len><address>`,
    // the value `<len><label>`; strip both (a broken prefix means the
    // record is unreadable → skipped, never an error).
    let mut names: BTreeMap<String, NameRec> = BTreeMap::new();
    for r in &recs {
        if (r.ty == "name" || r.ty == "purpose") && !r.unknown {
            let (an, ac) = match compact_size(r.extra) {
                Some(t) => t,
                None => continue,
            };
            let (addr, _rest) = match take_bytes(r.extra, ac, an) {
                Some(t) => t,
                None => continue,
            };
            let (vn, vc) = match compact_size(r.value) {
                Some(t) => t,
                None => continue,
            };
            let (label, _rest) = match take_bytes(r.value, vc, vn) {
                Some(t) => t,
                None => continue,
            };
            let address = String::from_utf8_lossy(addr).into_owned();
            let value = String::from_utf8_lossy(label).into_owned();
            // An address-book entry exists once EITHER is written (Core
            // inserts the entry in both cases); `name` fills the label,
            // `purpose` marks the entry without a label.
            let slot = names.entry(address.clone()).or_insert(NameRec {
                value: String::new(),
            });
            if r.ty == "name" {
                slot.value = value;
            }
        }
    }

    // defaultkey: shape-checked only (Core validates it to detect
    // corruption, walletdb.cpp:464-473); the importer does not use it.
    // The value is a size-prefixed CPubKey (pubkey.h:128-134); a broken
    // prefix reads as an invalid key in Core, so it is refused here too.
    for r in &recs {
        if r.ty == "defaultkey" && !r.unknown {
            match pubkey_field(r.value) {
                Some(p) if valid_pubkey_shape(p) => {}
                _ => {
                    return Err(ImportError::MalformedRecord {
                        rtype: "defaultkey",
                    });
                }
            }
        }
    }

    // flags: 8-byte u64 (Core maps a flags failure to TOO_NEW; a broken
    // shape is refused here with the specific reason instead).
    for r in &recs {
        if r.ty == "flags" && !r.unknown && r.value.len() != 8 {
            return Err(ImportError::MalformedRecord { rtype: "flags" });
        }
        // A non-zero value means Core carried wallet flags this plain
        // import does not interpret; counted (above), not refused.
    }

    // keys: the full parse (all sub-checks are fatal in Core).
    let mut keys: Vec<DumpKey> = Vec::new();
    // (scalar, compressed) — for the HD check (B). The scalar rides in
    // Zeroizing (finding F6: this vec was plain `[u8; 32]` before).
    let mut key_scalars: Vec<(Zeroizing<[u8; 32]>, bool)> = Vec::new();
    // Finding F3: Core keeps a birthday only while every key still has
    // keymeta (walletdb.cpp:712-715); a key without metadata makes it
    // unknown (full history).
    let mut keymeta_complete = true;
    for r in &recs {
        if r.ty != "key" || r.unknown {
            continue;
        }
        let parsed = parse_key_record(r.extra, r.value)?;
        let m = meta.get(r.extra);
        if m.is_none() {
            keymeta_complete = false;
        }
        let time = m.map(|m| m.time).unwrap_or(1);
        let address = Address::p2pkh(Hash160::from_stored(hash160(&parsed.pubkey)))
            .display(params)
            .to_string();
        let book = names.get(&address);
        let (marker, label) = match book {
            Some(n) => (KeyMarker::Label, Some(n.value.clone())),
            None => (KeyMarker::Change, None),
        };
        let hd_keypath = m.and_then(|m| m.origin.as_deref()).map(format_origin_path);
        keys.push(DumpKey {
            wif: Zeroizing::new(wif_encode(&parsed.scalar[..], parsed.compressed, params)),
            time,
            marker,
            label,
            address,
            hd_keypath,
            line: 0,
        });
        key_scalars.push((parsed.scalar, parsed.compressed));
    }

    // cscript (+ watchmeta times): the script under its stored hash.
    let mut script_times: BTreeMap<[u8; 20], i64> = BTreeMap::new();
    for r in &recs {
        if r.ty == "watchmeta" && !r.unknown {
            // The key suffix is the watched CScript itself (var_int size
            // + bytes); Core reads the script from the key and files the
            // metadata under CScriptID(script) (walletdb.cpp:451-459).
            // The value is a CKeyMetadata; the time is all the importer
            // uses. Non-fatal on breakage (Core warns and continues).
            let (n, c) = match compact_size(r.extra) {
                Some(t) => t,
                None => continue,
            };
            let script = match take_bytes(r.extra, c, n) {
                Some((s, _rest)) => s,
                None => continue,
            };
            if let Some(m) = parse_keymeta(r.value)
                && m.time > 0
            {
                script_times.insert(hash160(script), m.time);
            }
        }
    }
    let mut scripts: Vec<DumpScript> = Vec::new();
    for r in &recs {
        if r.ty != "cscript" || r.unknown {
            continue;
        }
        if r.extra.len() != 20 {
            return Err(ImportError::MalformedRecord { rtype: "cscript" });
        }
        // value = <compact len><script>
        let (n, c) =
            compact_size(r.value).ok_or(ImportError::MalformedRecord { rtype: "cscript" })?;
        let script = match take_bytes(r.value, c, n) {
            Some((s, _rest)) => s,
            None => return Err(ImportError::MalformedRecord { rtype: "cscript" }),
        };
        let script = script.to_vec();
        // The script must sit under the hash the record is keyed by.
        let h = hash160(&script);
        if &h[..] != r.extra {
            return Err(ImportError::MalformedRecord { rtype: "cscript" });
        }
        let address = Address::p2sh(Hash160::from_stored(hash160(&script)))
            .display(params)
            .to_string();
        scripts.push(DumpScript {
            time: script_times.get(&h).copied(),
            script,
            address,
            line: 0,
        });
    }

    // bestblock / bestblock_nomerkle: a CBlockLocator — hint only.
    let mut best_tip: Option<Hash256> = None;
    for ty in ["bestblock", "bestblock_nomerkle"] {
        if let Some(r) = recs.iter().find(|r| r.ty == ty && !r.unknown)
            && let Some(h) = parse_locator_tip(r.value)
        {
            best_tip = Some(h);
            break;
        }
    }

    // hdchain + hdpubkey: the HD decision (card point 4).
    let mut hdchain: Option<HdChain> = None;
    for r in &recs {
        if r.ty == "hdchain" && !r.unknown {
            hdchain = Some(parse_hdchain(r.value)?);
        }
    }
    let mut hdpubs: Vec<HdPubKey> = Vec::new();
    for r in &recs {
        if r.ty == "hdpubkey"
            && !r.unknown
            && let Some(p) = parse_hdpubkey(r.extra, r.value)
        {
            hdpubs.push(p);
        }
    }

    let (hd, fallback) = match hdchain {
        None => (None, None),
        Some(chain) => match hd_decision(&chain, &hdpubs, &key_scalars, &meta, params) {
            Ok(kc) => {
                let xprv = Zeroizing::new(kc.xprv().to_string());
                let xpub = kc.xpub().to_string();
                let accounts: Vec<DumpCounters> = chain
                    .accounts
                    .iter()
                    .map(|(_, &(ext, inner))| DumpCounters {
                        external: ext,
                        internal: inner,
                    })
                    .collect();
                let max = chain.accounts.keys().next_back().copied().unwrap_or(0);
                let missing: Vec<u32> = (0..=max)
                    .filter(|i| !chain.accounts.contains_key(i))
                    .collect();
                let mn = Mnemonic::from_words(chain.mnemonic.as_str())?;
                (
                    Some(HdSection {
                        mnemonic: mn,
                        passphrase: chain.passphrase.clone(),
                        seed: chain.seed.clone(),
                        xprv,
                        xpub,
                        accounts,
                        missing_accounts: missing,
                        mnemonic_line: 0,
                        passphrase_line: 0,
                        seed_line: 0,
                        xprv_line: 0,
                        xpub_line: 0,
                    }),
                    None,
                )
            }
            Err(fb) => (None, Some(fb)),
        },
    };

    // ---- Assemble ----------------------------------------------------------
    let header = DumpHeader {
        // A wallet.dat has no "created by Core <version>" line; the fields
        // carry what the records say: the best-block tip as a hint (a
        // block locator has no height), nothing else.
        version: String::new(),
        created_on: 0,
        best_block_height: -1,
        best_block_hash: best_tip.map(|h| h.to_display_hex()),
        best_block_time: None,
    };
    let _ = (unknown, skipped); // counted for the record (see module docs)

    Ok((
        DumpFile {
            header,
            hd,
            keys,
            scripts,
            line_counts: LineCounts::default(),
        },
        fallback,
        keymeta_complete,
    ))
}

/// Split a record key into (type string, rest). `None` when the compact
/// prefix is broken or claims more bytes than the key holds (counted
/// unknown, never an error — see the module docs).
fn split_type(key: &[u8]) -> Option<(&str, &[u8])> {
    let (len, consumed) = compact_size(key)?;
    let (ty_bytes, extra) = take_bytes(key, consumed, len)?;
    let ty = std::str::from_utf8(ty_bytes).ok()?;
    Some((ty, extra))
}

/// Core's compact size (serialize.h ReadCompactSize): 0xFD/0xFE/0xFF lead
/// 2/4/8 more bytes AFTER the prefix byte. Returns `(value, bytes
/// consumed)`; `None` when the declared tail runs past the buffer.
fn compact_size(buf: &[u8]) -> Option<(u64, usize)> {
    let first = *buf.first()?;
    let (v, n) = match first {
        0xFF => {
            // The 64-bit length is the 8 bytes AFTER the prefix byte
            // (finding F5: reading 8 bytes including the prefix misread
            // every hostile field that way).
            if buf.len() < 9 {
                return None;
            }
            (u64::from_le_bytes(buf[1..9].try_into().ok()?), 9)
        }
        0xFE => {
            if buf.len() < 5 {
                return None;
            }
            (
                u32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]) as u64,
                5,
            )
        }
        0xFD => {
            if buf.len() < 3 {
                return None;
            }
            (u16::from_le_bytes([buf[1], buf[2]]) as u64, 3)
        }
        f => (u64::from(f), 1),
    };
    Some((v, n))
}

/// Take `n` bytes from `buf` at offset `c` (right after the compact-size
/// prefix read on the same buffer), checking WITHOUT adding: for a hostile
/// declared length near 2^64 the old `c + n` overflowed — a debug-build
/// panic, a release wrap (finding F1). Returns the `n` bytes and the
/// remainder; `None` when the declared tail does not fit (or `c` is
/// already past the end).
fn take_bytes(buf: &[u8], c: usize, n: u64) -> Option<(&[u8], &[u8])> {
    if c > buf.len() || n > (buf.len() - c) as u64 {
        return None;
    }
    let n = n as usize; // bounded by buf.len() - c: the cast cannot truncate
    Some((&buf[c..c + n], &buf[c + n..]))
}

fn i32le(buf: &[u8]) -> Option<i32> {
    Some(i32::from_le_bytes(buf.get(0..4)?.try_into().ok()?))
}

fn u32le(buf: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(0..4)?.try_into().ok()?))
}

fn i64le(buf: &[u8]) -> Option<i64> {
    Some(i64::from_le_bytes(buf.get(0..8)?.try_into().ok()?))
}

/// A `CPubKey` raw-serialized: 33 bytes starting 02/03 (compressed) or 65
/// bytes starting 04 (uncompressed).
fn valid_pubkey_shape(b: &[u8]) -> bool {
    (b.len() == 33 && matches!(b[0], 2 | 3)) || (b.len() == 65 && b[0] == 4)
}

/// A `CPubKey` field on disk is serialized "as if this was a byte vector"
/// (pubkey.h:128-134): a compact-size length followed by the key bytes.
/// Strips the prefix and returns the raw public key; `None` when the
/// prefix is broken or runs past the end.
fn pubkey_field(b: &[u8]) -> Option<&[u8]> {
    let (n, c) = compact_size(b)?;
    take_bytes(b, c, n).map(|(k, _rest)| k)
}

/// A `keymeta` value (walletdb.h CKeyMetadata): `nVersion i32 + nCreateTime
/// i64`, and when `nVersion >= 12` a `KeyOriginInfo` (fingerprint 4 bytes +
/// path vector) plus the `has_key_origin` flag. `None` = broken (the key
/// simply has no metadata — non-fatal, as in Core).
fn parse_keymeta(value: &[u8]) -> Option<KeyMeta> {
    let nversion = i32le(value)?;
    let time = i64le(&value[4..])?;
    let mut origin = None;
    if nversion >= 12 {
        let p = &value[12..];
        // fingerprint (4) + compact N + N u32 + has flag (1)
        if p.len() >= 4 {
            let (n, c) = compact_size(&p[4..])?;
            let n = n as usize;
            if n > 1024 {
                return None; // a derivation depth past this is a broken record
            }
            // n is bounded above, so n*4+1 cannot overflow; the take
            // checks the remainder (the steps plus the has_key_origin
            // flag byte).
            let (body, _rest) = take_bytes(p, 4 + c, n as u64 * 4 + 1)?;
            let mut steps = Vec::with_capacity(n);
            for i in 0..n {
                steps.push(u32le(&body[i * 4..])?);
            }
            if body[n * 4] != 0 {
                origin = Some(steps);
            }
        }
    }
    Some(KeyMeta { time, origin })
}

/// A `key` record's value (walletdb.cpp:289-340): `<compact len><CPrivKey
/// DER [214|279]>[stored hash 32]`. All sub-checks are fatal in Core
/// (IsKeyType → CORRUPT): the public key shape, the DER form, the scalar,
/// (always — the card demands it even when the hash is
/// there), and the stored hash when present and non-null.
fn parse_key_record(extra: &[u8], value: &[u8]) -> Result<ParsedKey, ImportError> {
    let secp = Secp256k1::new();
    // The record key carries the public key as a size-prefixed CPubKey
    // (pubkey.h:128-134); strip the prefix before the shape check.
    let pubk = pubkey_field(extra).ok_or(ImportError::KeyCorrupt)?;
    if !valid_pubkey_shape(pubk) {
        return Err(ImportError::KeyCorrupt);
    }
    let compressed = pubk[0] != 4;
    let (len, c) = compact_size(value).ok_or(ImportError::KeyCorrupt)?;
    if len != PRIV_COMPRESSED as u64 && len != PRIV_UNCOMPRESSED as u64 {
        return Err(ImportError::KeyCorrupt);
    }
    // One of two constants above, so the cast cannot truncate; every use
    // of `len` below is a plain fits-check on that constant.
    let len = len as usize;
    // The length is one of two constants above, so the take is a plain
    // fits-check.
    let der = take_bytes(value, c, len as u64)
        .ok_or(ImportError::KeyCorrupt)?
        .0;
    // CPrivKey DER (key.cpp `ec_privkey_export_der`): `0x30` SEQUENCE,
    // then the long-form length (`0x81 0xD3` = 211 for the 214-byte
    // compressed form, `0x82 0x01 0x13` = 275 for the 279-byte
    // uncompressed form), then `0x02 0x01 0x01` (version 1) and
    // `0x04 0x20` — the OCTET STRING is ALWAYS 32 bytes: the raw scalar
    // (a small scalar is naturally left-padded inside it), followed by
    // the static curve-ASN.1 middle and the public key itself.
    let lb = match der[1] {
        0x81 => 1,
        0x82 => 2,
        _ => return Err(ImportError::KeyCorrupt),
    };
    let seq_len = if lb == 1 {
        usize::from(der.get(2).copied().ok_or(ImportError::KeyCorrupt)?)
    } else {
        let hi = der.get(2).copied().ok_or(ImportError::KeyCorrupt)? as usize;
        let lo = der.get(3).copied().ok_or(ImportError::KeyCorrupt)? as usize;
        hi << 8 | lo
    };
    if 2 + lb + seq_len != len {
        return Err(ImportError::KeyCorrupt);
    }
    let base = 2 + lb;
    let want = [0x02u8, 0x01, 0x01, 0x04, 0x20];
    if der.get(base..base + 5) != Some(&want) {
        return Err(ImportError::KeyCorrupt);
    }
    if base + 5 + 32 > len {
        return Err(ImportError::KeyCorrupt);
    }
    let raw: [u8; 32] = der[base + 5..base + 5 + 32]
        .try_into()
        .ok()
        .ok_or(ImportError::KeyCorrupt)?;
    let scalar = Zeroizing::new(raw);
    let secret = SecretKey::from_slice(&scalar[..]).map_err(|_| ImportError::KeyCorrupt)?;

    // Always derive the point and compare (card point 3 — Core's ECDSA
    // checksum, walletdb.cpp:333-351).
    let pk = secp256k1::PublicKey::from_secret_key(&secp, &secret);
    let ser: Vec<u8> = if compressed {
        pk.serialize().to_vec()
    } else {
        pk.serialize_uncompressed().to_vec()
    };
    if ser != pubk {
        return Err(ImportError::KeyPubkeyMismatch);
    }

    // The stored hash (present in newer wallets): Hash(pubkey || privkey),
    // all-zero meaning "none". Trailing bytes beyond the 32 are tolerated
    // (Core stops reading there).
    let rest = &value[c + len..];
    if rest.len() >= 32 && rest[..32] != [0u8; 32] {
        let mut acc = Vec::with_capacity(pubk.len() + len);
        acc.extend_from_slice(pubk);
        acc.extend_from_slice(der);
        if sha256d(&acc) != rest[..32] {
            return Err(ImportError::KeyHashMismatch);
        }
    }

    Ok(ParsedKey {
        scalar, // moved out of the Zeroizing (finding F6: no plain copy)
        compressed,
        pubkey: pubk.to_vec(),
    })
}

/// The pieces of a `key` record the importer keeps. The scalar rides in
/// `Zeroizing` (finding F6: it was a plain `[u8; 32]` before) and is
/// moved on, never copied.
struct ParsedKey {
    scalar: Zeroizing<[u8; 32]>,
    compressed: bool,
    pubkey: Vec<u8>,
}

/// An `hdchain` value (hdchain.h CHDChain): `nVersion i32 (== 1) + id
/// uint256 + fCrypted u8 (must be 0 — a plain wallet) + vchSeed (compact) +
/// vchMnemonic (compact) + vchMnemonicPassphrase (compact) + mapAccounts
/// (compact N + N × [account u32, external u32, internal u32])`. Any
/// mismatch is a damaged record (Core: IsKeyType → CORRUPT).
fn parse_hdchain(value: &[u8]) -> Result<HdChain, ImportError> {
    let bad = || ImportError::HdCorrupt;
    if i32le(value) != Some(1) {
        return Err(bad());
    }
    let id = value.get(4..36).ok_or_else(bad)?;
    let f_crypted = *value.get(36).ok_or_else(bad)?;
    if f_crypted != 0 {
        // An encrypted seed in a file with no mkey record — damaged for
        // this importer (the encrypted wallet is refused anyway before
        // this point is reached in practice).
        return Err(bad());
    }
    let p = &value[37..];
    let (sn, sc) = compact_size(p).ok_or_else(bad)?;
    let sn = sn as usize;
    if !(16..=64).contains(&sn) {
        return Err(bad());
    }
    let seed_b = match take_bytes(p, sc, sn as u64) {
        Some((b, _rest)) => b,
        None => return Err(bad()),
    };
    let seed = Zeroizing::new(seed_b.to_vec());
    if sha256d(&seed) != id[..] {
        return Err(bad());
    }
    let p = &p[sc + sn..]; // fits: the take above proved sc + sn <= p.len()
    let (mn, mc) = compact_size(p).ok_or_else(bad)?;
    let mn_b = match take_bytes(p, mc, mn) {
        Some((b, _rest)) => b,
        None => return Err(bad()),
    };
    let mnemonic = Zeroizing::new(String::from_utf8_lossy(mn_b).into_owned());
    let p = &p[mc + mn as usize..]; // fits: the take proved it
    let (pn, pc) = compact_size(p).ok_or_else(bad)?;
    let pn_b = match take_bytes(p, pc, pn) {
        Some((b, _rest)) => b,
        None => return Err(bad()),
    };
    let passphrase = Zeroizing::new(String::from_utf8_lossy(pn_b).into_owned());
    let p = &p[pc + pn as usize..]; // fits: the take proved it
    let (an, ac) = compact_size(p).ok_or_else(bad)?;
    let an = an as usize;
    if an > 1_000_000 {
        return Err(bad());
    }
    // an is bounded above, so an*12 cannot overflow.
    let acc = match take_bytes(p, ac, an as u64 * 12) {
        Some((b, _rest)) => b,
        None => return Err(bad()),
    };
    let mut accounts = BTreeMap::new();
    for i in 0..an {
        let off = i * 12;
        let acct = u32le(&acc[off..]).ok_or_else(bad)?;
        let ext = u32le(&acc[off + 4..]).ok_or_else(bad)?;
        let inner = u32le(&acc[off + 8..]).ok_or_else(bad)?;
        accounts.insert(acct, (ext, inner));
    }
    Ok(HdChain {
        seed,
        mnemonic,
        passphrase,
        accounts,
    })
}

/// An `hdpubkey` record (walletdb.cpp:522-540): the key carries the
/// `CExtPubKey.pubkey` raw bytes; the value is the full `CHDPubKey` —
/// `nVersion i32 (== 1) + CExtPubKey (74) + hdchainID (32) + nAccountIndex
/// u32 + nChangeIndex u32`. The two public keys must agree (Core: "CHDPubKey
/// corrupt"); structural failures are NON-fatal in Core (warn + continue),
/// so this returns `Option`: broken records are excluded, not refused.
fn parse_hdpubkey(extra: &[u8], value: &[u8]) -> Option<HdPubKey> {
    // The record key carries the public key as a size-prefixed CPubKey
    // (pubkey.h:128-134); Core compares it to the ext key's inner pubkey
    // (walletdb.cpp:522-539).
    let pubk = pubkey_field(extra)?;
    if i32le(value) != Some(1) {
        return None;
    }
    // CHDPubKey (hdchain.h:137-157): nVersion + CExtPubKey — which is
    // itself serialized as compact(74) + 74 bytes (depth u8 +
    // fingerprint [4] + child u32le + chainCode [32] + pubkey at offset
    // 41, pubkey.h:219-231) — + hdchainID + account + change.
    if value.len() < 4 + 1 + 74 + 32 + 8 {
        return None;
    }
    let (n, c) = compact_size(&value[4..])?;
    let n = n as usize;
    if n != 74 || c + n > value.len() - 4 {
        return None;
    }
    let ext = &value[4 + c..4 + c + n];
    let index = u32le(&ext[5..9])?;
    let inner_pub = &ext[41..41 + 33];
    if !valid_pubkey_shape(inner_pub) || inner_pub != pubk {
        return None;
    }
    let account = u32le(&value[4 + c + n + 32..])?;
    let change = u32le(&value[4 + c + n + 32 + 4..])?;
    Some(HdPubKey {
        pubkey: pubk.to_vec(),
        account,
        change,
        index,
    })
}

/// The card's HD decision (point 4): the stored `hdchain` becomes an
/// [`HdSection`] only if (A) the words + passphrase reproduce the stored
/// seed byte for byte and (B) the seed-derived public key of at least one
/// first-account `hdpubkey`/`key` record matches. On success the
/// seed-derived keychain is returned (for the xprv/xpub the section
/// carries).
fn hd_decision(
    chain: &HdChain,
    hdpubs: &[HdPubKey],
    keys: &[(Zeroizing<[u8; 32]>, bool)],
    meta: &BTreeMap<Vec<u8>, KeyMeta>,
    params: &Params,
) -> Result<Keychain, HdFallback> {
    // (A) words → BIP39 seed → byte-for-byte equal to the stored seed.
    let words = chain.mnemonic.as_str();
    if words.trim().is_empty() {
        return Err(HdFallback::NoMnemonic);
    }
    let mnemonic = Mnemonic::from_words(words).map_err(|_| HdFallback::SeedMismatch)?;
    let derived = mnemonic.seed(&chain.passphrase);
    if derived.as_slice() != chain.seed.as_slice() {
        return Err(HdFallback::SeedMismatch);
    }
    let kc = Keychain::from_seed(&chain.seed, params).map_err(|_| HdFallback::NoMatchingKey)?;

    let Some(first) = chain.accounts.keys().next().copied() else {
        return Err(HdFallback::NoMatchingKey);
    };
    let coin = params.bip44_coin_type;
    let hard = 0x8000_0000u32;

    // (B) first: the first account's `hdpubkey` records — the leaf derived
    // from the stored seed must equal a stored public key.
    let matched = hdpubs.iter().any(|p| {
        p.account == first
            && kc
                .pubkey_at(p.account, p.change == 1, p.index)
                .ok()
                .is_some_and(|pk| pk.serialize().to_vec() == p.pubkey)
    });
    // (B) second: plain `key` records whose key-origin path is
    // `44'/coin'/first'/{0,1}/<index>` (compressed only — the seed
    // regenerates compressed keys, P6-G08) and whose point the seed
    // regenerates.
    if matched {
        return Ok(kc);
    }
    let secp = Secp256k1::new();
    let matched = keys.iter().any(|(scalar, compressed)| {
        if !compressed {
            return false;
        }
        let secret = match SecretKey::from_slice(&scalar[..]) {
            Ok(s) => s,
            Err(_) => return false,
        };
        let pk = secp256k1::PublicKey::from_secret_key(&secp, &secret);
        let steps = match meta
            .get(&pk.serialize().to_vec())
            .and_then(|m| m.origin.as_deref())
        {
            Some(steps) if steps.len() == 5 => steps,
            _ => return false,
        };
        let (a0, a1, a2, c, idx) = (steps[0], steps[1], steps[2], steps[3], steps[4]);
        a0 & !hard == 44
            && a0 & hard != 0
            && a1 & !hard == coin
            && a1 & hard != 0
            && a2 & !hard == first
            && a2 & hard != 0
            && c <= 1
            && kc
                .pubkey_at(first, c == 1, idx)
                .ok()
                .is_some_and(|d| d == pk)
    });
    if matched {
        Ok(kc)
    } else {
        Err(HdFallback::NoMatchingKey)
    }
}

/// Format a key-origin path the way Core writes `hdkeypath=` in a dump
/// (rpcdump.cpp WriteHDKeypath): `m/` then each step, hardened steps
/// suffixed `'`.
fn format_origin_path(steps: &[u32]) -> String {
    let mut s = String::from("m");
    for &n in steps {
        if n & 0x8000_0000 != 0 {
            s.push_str(&format!("/{}'", n & 0x7FFF_FFFF));
        } else {
            s.push_str(&format!("/{n}"));
        }
    }
    s
}

/// The first hash of a `CBlockLocator` value — Core writes the 4-byte
/// stream version BEFORE the count (primitives/block.h:127-148), then
/// `<compact N><N × 32 bytes>`. The hash is stored in wire (internal)
/// byte order — `Hash256::from_stored` keeps it as-is and only the
/// display side reverses (AGENTS rule 7).
fn parse_locator_tip(value: &[u8]) -> Option<Hash256> {
    if value.len() < 4 {
        return None;
    }
    let p = &value[4..]; // skip the stream version
    let (n, c) = compact_size(p)?;
    if n == 0 || n > 1_000_000 {
        return None;
    }
    let body = take_bytes(p, c, n.checked_mul(32)?)?.0;
    Some(Hash256::from_stored(body[..32].try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use rl_primitives::address::wif_parse;

    const P: rl_primitives::network::Params = rl_primitives::network::Params::REGTEST;

    /// A synthetic record: `<compact len><type><extra>` → value.
    fn rec(ty: &str, extra: &[u8], value: &[u8]) -> (Vec<u8>, Zeroizing<Vec<u8>>) {
        let mut k = vec![ty.len() as u8];
        k.extend_from_slice(ty.as_bytes());
        k.extend_from_slice(extra);
        (k, Zeroizing::new(value.to_vec()))
    }

    /// A `CPubKey` field as Core serializes it on disk: "as if this was a
    /// byte vector" (pubkey.h:128-134) — compact-size length + bytes.
    fn pk_field(pk: &[u8]) -> Vec<u8> {
        let mut v = vec![pk.len() as u8];
        v.extend_from_slice(pk);
        v
    }

    /// The CPrivKey DER as Core lays it out (`ec_privkey_export_der`):
    /// the exact header, the full 32-byte scalar, then zero-filled middle
    /// and public key (the importer only checks the total length of the
    /// trailing part, not its contents).
    fn der_privkey(scalar: &[u8; 32], compressed: bool) -> Vec<u8> {
        let total = if compressed { 214 } else { 279 };
        let mut v = if compressed {
            vec![0x30, 0x81, 0xD3, 0x02, 0x01, 0x01, 0x04, 0x20]
        } else {
            vec![0x30, 0x82, 0x01, 0x13, 0x02, 0x01, 0x01, 0x04, 0x20]
        };
        v.extend_from_slice(scalar);
        let pk = pubkey_of(scalar, compressed);
        let middle = total - v.len() - pk.len();
        v.extend(std::iter::repeat_n(0u8, middle));
        v.extend_from_slice(&pk);
        v
    }

    fn pubkey_of(scalar: &[u8; 32], compressed: bool) -> Vec<u8> {
        let secp = Secp256k1::new();
        let sk = SecretKey::from_slice(scalar).expect("test scalar");
        let pk = secp256k1::PublicKey::from_secret_key(&secp, &sk);
        if compressed {
            pk.serialize().to_vec()
        } else {
            pk.serialize_uncompressed().to_vec()
        }
    }

    /// A `key` record value: `<compact len><der>[<hash 32>]`.
    fn key_value(scalar: &[u8; 32], compressed: bool, with_hash: bool) -> Vec<u8> {
        let der = der_privkey(scalar, compressed);
        let n = der.len();
        let mut v = if n < 0xfd {
            vec![n as u8]
        } else {
            // The 279-byte uncompressed CPrivKey does not fit in one
            // compact-size byte: 0xFD + 16-bit little-endian length.
            vec![0xFD, (n & 0xff) as u8, ((n >> 8) & 0xff) as u8]
        };
        v.extend_from_slice(&der);
        if with_hash {
            let pk = pubkey_of(scalar, compressed);
            let mut acc = pk.clone();
            acc.extend_from_slice(&der);
            v.extend_from_slice(&sha256d(&acc));
        }
        v
    }

    fn key_rec(
        scalar: &[u8; 32],
        compressed: bool,
        with_hash: bool,
    ) -> (Vec<u8>, Zeroizing<Vec<u8>>) {
        let pk = pubkey_of(scalar, compressed);
        rec(
            "key",
            &pk_field(&pk),
            &key_value(scalar, compressed, with_hash),
        )
    }

    /// A 32-byte test scalar (fixed — not a real user key).
    fn scalar(b: u8) -> [u8; 32] {
        let mut s = [0u8; 32];
        s[31] = b;
        s
    }

    // ---- classification & refusals -------------------------------------

    #[test]
    fn unknown_types_are_counted_not_errors() {
        let s = scalar(0x21);
        let mut recs = vec![key_rec(&s, true, true)];
        recs.push(rec("futuretype", b"xyz", b"zz"));
        recs.push((vec![0x00], Zeroizing::new(vec![0u8]))); // empty type
        let (file, fb, _) = parse_records(&recs, &P).expect("unknown types are skipped");
        assert_eq!(file.keys.len(), 1);
        assert!(fb.is_none());
    }

    #[test]
    fn encrypted_wallets_are_refused() {
        let s = scalar(0x21);
        let mut recs = vec![key_rec(&s, true, true)];
        recs.push(rec(
            "mkey",
            &0u8.to_le_bytes(),
            b"0123456789abcdef0123456789abcdef",
        ));
        let e = parse_records(&recs, &P).unwrap_err();
        assert_eq!(e, ImportError::Encrypted);

        // A truly encrypted wallet stores its keys as `ckey` and has no
        // plaintext `key` records at all.
        let recs = vec![rec("ckey", &0u8.to_le_bytes(), b"\x00\x00\x00\x00")];
        assert_eq!(
            parse_records(&recs, &P).unwrap_err(),
            ImportError::Encrypted
        );

        let recs = vec![rec("chdchain", b"", b"\x01\x00\x00\x00")];
        assert_eq!(
            parse_records(&recs, &P).unwrap_err(),
            ImportError::Encrypted
        );
    }

    #[test]
    fn mixed_key_and_ckey_is_the_specific_error() {
        let s = scalar(0x21);
        let mut recs = vec![key_rec(&s, true, true)];
        recs.push(rec("ckey", &0u8.to_le_bytes(), b"\x00\x00\x00\x00"));
        assert_eq!(
            parse_records(&recs, &P).unwrap_err(),
            ImportError::MixedKeyCkey
        );
    }

    #[test]
    fn wkey_is_refused() {
        let recs = vec![rec("wkey", b"00", b"0123456789abcdef")];
        assert_eq!(parse_records(&recs, &P).unwrap_err(), ImportError::Wkey);
    }

    #[test]
    fn minversion_above_latest_is_too_new() {
        let recs = vec![rec("minversion", b"", &(99_999_999i32).to_le_bytes())];
        let e = parse_records(&recs, &P).unwrap_err();
        assert_eq!(
            e,
            ImportError::TooNew {
                minversion: 99_999_999,
                latest: FEATURE_LATEST
            }
        );
        // Exactly FEATURE_LATEST is accepted.
        let ok = vec![rec("minversion", b"", &FEATURE_LATEST.to_le_bytes())];
        assert!(parse_records(&ok, &P).is_ok());
        // Not 4 bytes → malformed.
        let bad = vec![rec("minversion", b"", &[1, 2])];
        assert_eq!(
            parse_records(&bad, &P).unwrap_err(),
            ImportError::MalformedRecord {
                rtype: "minversion"
            }
        );
    }

    // ---- key records ------------------------------------------------------

    #[test]
    fn key_round_trip_compressed_with_hash() {
        let s = scalar(0x2a);
        let file = parse_records(&[key_rec(&s, true, true)], &P).expect("ok").0;
        assert_eq!(file.keys.len(), 1);
        let k = &file.keys[0];
        // The WIF round-trips to the same scalar and compression flag.
        let (payload, compressed) = wif_parse(k.wif.as_str(), &P).expect("wif");
        assert_eq!(payload.as_slice(), &s[..]);
        assert!(compressed);
        assert_eq!(
            k.address,
            Address::p2pkh(Hash160::from_stored(hash160(&pubkey_of(&s, true))))
                .display(&P)
                .to_string()
        );
        assert_eq!(k.time, 1); // no keymeta → unknown
        assert_eq!(k.marker, KeyMarker::Change);
        assert!(k.label.is_none());
        assert!(k.hd_keypath.is_none());
    }

    #[test]
    fn key_round_trip_uncompressed_without_hash() {
        let s = scalar(0x2b);
        let file = parse_records(&[key_rec(&s, false, false)], &P)
            .expect("ok")
            .0;
        let k = &file.keys[0];
        let (payload, compressed) = wif_parse(k.wif.as_str(), &P).expect("wif");
        assert_eq!(payload.as_slice(), &s[..]);
        assert!(!compressed);
    }

    #[test]
    fn key_left_padded_octets() {
        // A small scalar is stored as the full 32-byte octet string
        // (naturally left-padded with zeros).
        let mut s = [0u8; 32];
        s[31] = 0x2c;
        let file = parse_records(&[key_rec(&s, true, true)], &P).expect("ok").0;
        let (payload, _) = wif_parse(file.keys[0].wif.as_str(), &P).expect("wif");
        assert_eq!(payload.as_slice(), &s[..]);
    }

    #[test]
    fn key_corrupt_forms() {
        let s = scalar(0x2d);
        let pk = pubkey_of(&s, true);
        // Wrong DER length (neither 214 nor 279).
        let mut v = key_value(&s, true, false);
        v[0] = 100;
        assert_eq!(
            parse_records(&[rec("key", &pk_field(&pk), &v)], &P).unwrap_err(),
            ImportError::KeyCorrupt
        );

        // Broken octet-string tag.
        let mut v = key_value(&s, true, false);
        v[7] = 0xff;
        assert_eq!(
            parse_records(&[rec("key", &pk_field(&pk), &v)], &P).unwrap_err(),
            ImportError::KeyCorrupt
        );

        // Zero scalar fails secp256k1 verification. Take a well-formed
        // 214-byte record and zero its stored scalar (the public key in
        // the record stays the valid one; the parser checks the scalar
        // itself, and Core does the same via CKey::Set).
        let zero = [0u8; 32];
        let mut v = key_value(&s, true, false);
        v[8..40].copy_from_slice(&zero);
        assert_eq!(
            parse_records(&[rec("key", &pk_field(&pk), &v)], &P).unwrap_err(),
            ImportError::KeyCorrupt
        );
    }

    #[test]
    fn key_pubkey_mismatch() {
        let s = scalar(0x2e);
        let other = scalar(0x2f);
        let v = key_value(&s, true, false);
        let e =
            parse_records(&[rec("key", &pk_field(&pubkey_of(&other, true)), &v)], &P).unwrap_err();
        assert_eq!(e, ImportError::KeyPubkeyMismatch);
    }

    #[test]
    fn key_hash_mismatch() {
        let s = scalar(0x30);
        let mut v = key_value(&s, true, true);
        *v.last_mut().expect("hash present") ^= 0x01;
        let e = parse_records(&[rec("key", &pk_field(&pubkey_of(&s, true)), &v)], &P).unwrap_err();
        assert_eq!(e, ImportError::KeyHashMismatch);
    }

    #[test]
    fn bad_pubkey_shape_is_corrupt() {
        let s = scalar(0x31);
        let v = key_value(&s, true, false);
        let e = parse_records(&[rec("key", &[0x05, 0x00], &v)], &P).unwrap_err();
        assert_eq!(e, ImportError::KeyCorrupt);
    }

    // ---- metadata, names, labels -----------------------------------------

    #[test]
    fn keymeta_v12_with_origin_gives_time_and_path() {
        let s = scalar(0x32);
        // keymeta value: nVersion=12, nTime=1_700_000_000, fingerprint 4,
        // path [44', 200', 0', 0, 0] (5 steps), has_key_origin=1.
        let mut v = Vec::new();
        v.extend_from_slice(&12i32.to_le_bytes());
        v.extend_from_slice(&1_700_000_000i64.to_le_bytes());
        v.extend_from_slice(&[0u8; 4]);
        v.push(5);
        for step in [44u32 | 0x8000_0000, 200 | 0x8000_0000, 0x8000_0000, 0, 0] {
            v.extend_from_slice(&step.to_le_bytes());
        }
        v.push(1);
        let mut recs = vec![key_rec(&s, true, true)];
        recs.push(rec("keymeta", &pk_field(&pubkey_of(&s, true)), &v));
        let file = parse_records(&recs, &P).expect("ok").0;
        assert_eq!(file.keys[0].time, 1_700_000_000);
        assert_eq!(
            file.keys[0].hd_keypath.as_deref(),
            Some("m/44'/200'/0'/0/0")
        );
    }

    #[test]
    fn keymeta_v1_has_no_origin() {
        let s = scalar(0x33);
        let mut v = Vec::new();
        v.extend_from_slice(&1i32.to_le_bytes());
        v.extend_from_slice(&1_600_000_000i64.to_le_bytes());
        let mut recs = vec![key_rec(&s, true, true)];
        recs.push(rec("keymeta", &pk_field(&pubkey_of(&s, true)), &v));
        let file = parse_records(&recs, &P).expect("ok").0;
        assert_eq!(file.keys[0].time, 1_600_000_000);
        assert!(file.keys[0].hd_keypath.is_none());
    }

    #[test]
    fn broken_keymeta_means_no_metadata() {
        let s = scalar(0x34);
        let mut recs = vec![key_rec(&s, true, true)];
        recs.push(rec("keymeta", &pk_field(&pubkey_of(&s, true)), b"ab")); // truncated
        let file = parse_records(&recs, &P).expect("ok").0;
        assert_eq!(file.keys[0].time, 1);
        assert!(file.keys[0].hd_keypath.is_none());
    }

    #[test]
    fn name_gives_label_and_marker() {
        let s = scalar(0x35);
        let addr = parse_records(&[key_rec(&s, true, true)], &P)
            .expect("ok")
            .0
            .keys[0]
            .address
            .clone();
        let mut recs = vec![key_rec(&s, true, true)];
        // Core writes BOTH halves compact-prefixed (walletdb.cpp:219-228):
        // the key is `<len><address string>`, the value `<len><label>`.
        let mut extra = vec![addr.len() as u8];
        extra.extend_from_slice(addr.as_bytes());
        let mut value = vec![b"alice".len() as u8];
        value.extend_from_slice(b"alice");
        recs.push(rec("name", &extra, &value));
        let file = parse_records(&recs, &P).expect("ok").0;
        assert_eq!(file.keys[0].marker, KeyMarker::Label);
        assert_eq!(file.keys[0].label.as_deref(), Some("alice"));
        // Exactly one labeled entry: the book holds this key only.
        assert_eq!(
            file.keys
                .iter()
                .filter(|k| k.marker == KeyMarker::Label)
                .count(),
            1
        );
    }

    #[test]
    fn purpose_alone_marks_an_address_book_entry() {
        let s = scalar(0x36);
        let addr = parse_records(&[key_rec(&s, true, true)], &P)
            .expect("ok")
            .0
            .keys[0]
            .address
            .clone();
        let mut recs = vec![key_rec(&s, true, true)];
        // Same compact-prefixed shape as `name` (walletdb.cpp:224-228).
        let mut extra = vec![addr.len() as u8];
        extra.extend_from_slice(addr.as_bytes());
        let mut value = vec![b"receive".len() as u8];
        value.extend_from_slice(b"receive");
        recs.push(rec("purpose", &extra, &value));
        let file = parse_records(&recs, &P).expect("ok").0;
        // Core writes `label=` (empty) once ANY address-book entry exists.
        assert_eq!(file.keys[0].marker, KeyMarker::Label);
        assert_eq!(file.keys[0].label.as_deref(), Some(""));
    }

    // ---- scripts ------------------------------------------------------------

    #[test]
    fn cscript_round_trip_with_watchmeta_time() {
        let script = vec![0x01u8, 0x02, 0x03, 0x04, 0x05];
        let id = hash160(&script);
        let mut v = vec![script.len() as u8];
        v.extend_from_slice(&script);
        let mut recs = vec![rec("cscript", &id[..], &v)];
        // watchmeta: key = "watchmeta" + the size-prefixed CScript (the
        // importer files its time under the script's hash, as Core does —
        // walletdb.cpp:451-459); value = keymeta (v1, time 1_650_000_000).
        let mut meta = Vec::new();
        meta.extend_from_slice(&1i32.to_le_bytes());
        meta.extend_from_slice(&1_650_000_000i64.to_le_bytes());
        recs.push(rec("watchmeta", &v, &meta));
        let file = parse_records(&recs, &P).expect("ok").0;
        assert_eq!(file.scripts.len(), 1);
        assert_eq!(file.scripts[0].script, script);
        assert_eq!(
            file.scripts[0].address,
            Address::p2sh(Hash160::from_stored(id))
                .display(&P)
                .to_string()
        );
        assert_eq!(file.scripts[0].time, Some(1_650_000_000));
    }

    #[test]
    fn cscript_under_wrong_hash_is_malformed() {
        let script = vec![1u8, 2, 3];
        let mut v = vec![script.len() as u8];
        v.extend_from_slice(&script);
        let wrong = [9u8; 20];
        let e = parse_records(&[rec("cscript", &wrong, &v)], &P).unwrap_err();
        assert_eq!(e, ImportError::MalformedRecord { rtype: "cscript" });
    }

    // ---- hdchain / hdpubkey ---------------------------------------------------

    /// A valid `hdchain` value built around the stored seed bytes (the
    /// caller supplies them — condition A is about words vs these bytes).
    fn hdchain_value(
        words: &str,
        passphrase: &str,
        seed: &[u8; 64],
        accounts: &[(u32, u32, u32)],
    ) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&1i32.to_le_bytes());
        v.extend_from_slice(&sha256d(seed)); // id
        v.push(0); // fCrypted
        v.push(64);
        v.extend_from_slice(seed);
        let wb = words.as_bytes();
        v.push(wb.len() as u8);
        v.extend_from_slice(wb);
        let pb = passphrase.as_bytes();
        v.push(pb.len() as u8);
        v.extend_from_slice(pb);
        v.push(accounts.len() as u8);
        for &(a, e, i) in accounts {
            v.extend_from_slice(&a.to_le_bytes());
            v.extend_from_slice(&e.to_le_bytes());
            v.extend_from_slice(&i.to_le_bytes());
        }
        v
    }

    const WORDS: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    fn seed_of(words: &str, passphrase: &str) -> [u8; 64] {
        let mn = Mnemonic::from_words(words).expect("words");
        let s = mn.seed(passphrase);
        *s
    }

    #[test]
    fn hdchain_damage_is_refused() {
        let seed = seed_of(WORDS, "");
        // Version != 1.
        let mut v = hdchain_value(WORDS, "", &seed, &[(0, 5, 3)]);
        v[0] = 2;
        assert_eq!(
            parse_records(&[rec("hdchain", b"", &v)], &P).unwrap_err(),
            ImportError::HdCorrupt
        );
        // id != Hash(seed).
        let mut v = hdchain_value(WORDS, "", &seed, &[(0, 5, 3)]);
        v[4] ^= 0x01;
        assert_eq!(
            parse_records(&[rec("hdchain", b"", &v)], &P).unwrap_err(),
            ImportError::HdCorrupt
        );
        // fCrypted = 1.
        let mut v = hdchain_value(WORDS, "", &seed, &[(0, 5, 3)]);
        v[36] = 1;
        assert_eq!(
            parse_records(&[rec("hdchain", b"", &v)], &P).unwrap_err(),
            ImportError::HdCorrupt
        );
        // Truncated seed.
        let mut v = hdchain_value(WORDS, "", &seed, &[(0, 5, 3)]);
        v.truncate(v.len() - 10);
        assert_eq!(
            parse_records(&[rec("hdchain", b"", &v)], &P).unwrap_err(),
            ImportError::HdCorrupt
        );
    }

    #[test]
    fn hd_condition_a_and_b_give_the_section() {
        let seed = seed_of(WORDS, "");
        let kc = Keychain::from_seed(&seed, &P).expect("kc");
        let leaf = kc
            .pubkey_at(0, false, 0)
            .expect("leaf")
            .serialize()
            .to_vec();
        // hdpubkey record for account 0, chain 0, index 0.
        let mut ext = Vec::new();
        ext.push(1); // depth
        ext.extend_from_slice(&[0u8; 4]); // fingerprint
        ext.extend_from_slice(&0u32.to_le_bytes()); // child
        ext.extend_from_slice(&[7u8; 32]); // chainCode
        ext.extend_from_slice(&leaf); // pubkey
        let mut hv = Vec::new();
        hv.extend_from_slice(&1i32.to_le_bytes());
        hv.push(74); // CExtPubKey is serialized as compact(74) + 74 bytes
        hv.extend_from_slice(&ext);
        hv.extend_from_slice(&[3u8; 32]); // hdchainID
        hv.extend_from_slice(&0u32.to_le_bytes()); // account
        hv.extend_from_slice(&0u32.to_le_bytes()); // change
        let recs = vec![
            rec(
                "hdchain",
                b"",
                &hdchain_value(WORDS, "", &seed, &[(0, 5, 3)]),
            ),
            rec("hdpubkey", &pk_field(&leaf), &hv),
        ];
        let (file, fb, _) = parse_records(&recs, &P).expect("ok");
        assert!(fb.is_none());
        let hd = file.hd.as_ref().expect("HD section");
        assert_eq!(
            hd.accounts,
            vec![DumpCounters {
                external: 5,
                internal: 3
            }]
        );
        assert_eq!(hd.seed.as_slice(), &seed[..]);
        // REGTEST uses the tprv/tpub BIP32 base58 prefixes.
        assert!(hd.xprv.starts_with("tprv"));
        assert!(hd.xpub.starts_with("tpub"));
        // The section must survive import_file's cross-checks.
        let res = super::super::dumpwallet::import_file(&file, &P, &[]).expect("import_file");
        assert!(res.hd.is_some());
    }

    #[test]
    fn hd_seed_mismatch_falls_back_singly() {
        // A DIFFERENT mnemonic's seed is stored: condition A fails.
        let other = seed_of(
            "legal winner thank year wave sausage worth useful legal winner thank yellow",
            "",
        );
        let recs = vec![rec(
            "hdchain",
            b"",
            &hdchain_value(WORDS, "", &other, &[(0, 1, 1)]),
        )];
        let (file, fb, _) = parse_records(&recs, &P).expect("ok");
        assert_eq!(fb, Some(HdFallback::SeedMismatch));
        assert!(file.hd.is_none());
    }

    #[test]
    fn hd_no_matching_key_falls_back_singly() {
        let seed = seed_of(WORDS, "");
        // Condition A holds, but the only hdpubkey derives to a DIFFERENT
        // key (account 1 is not in the accounts map → not "first").
        let kc = Keychain::from_seed(&seed, &P).expect("kc");
        let leaf1 = kc
            .pubkey_at(1, false, 0)
            .expect("leaf")
            .serialize()
            .to_vec();
        let mut ext = Vec::new();
        ext.push(1);
        ext.extend_from_slice(&[0u8; 4]);
        ext.extend_from_slice(&0u32.to_le_bytes());
        ext.extend_from_slice(&[7u8; 32]);
        ext.extend_from_slice(&leaf1);
        let mut hv = Vec::new();
        hv.extend_from_slice(&1i32.to_le_bytes());
        hv.push(74); // CExtPubKey is serialized as compact(74) + 74 bytes
        hv.extend_from_slice(&ext);
        hv.extend_from_slice(&[3u8; 32]);
        hv.extend_from_slice(&1u32.to_le_bytes()); // account 1 — not first
        hv.extend_from_slice(&0u32.to_le_bytes());
        let recs = vec![
            rec(
                "hdchain",
                b"",
                &hdchain_value(WORDS, "", &seed, &[(0, 1, 1)]),
            ),
            rec("hdpubkey", &pk_field(&leaf1), &hv),
        ];
        let (file, fb, _) = parse_records(&recs, &P).expect("ok");
        assert_eq!(fb, Some(HdFallback::NoMatchingKey));
        assert!(file.hd.is_none());
    }

    #[test]
    fn hd_no_words_falls_back_singly() {
        let seed = seed_of(WORDS, "");
        let v = hdchain_value("", "", &seed, &[(0, 1, 1)]);
        let (file, fb, _) = parse_records(&[rec("hdchain", b"", &v)], &P).expect("ok");
        assert_eq!(fb, Some(HdFallback::NoMnemonic));
        assert!(file.hd.is_none());
    }

    // ---- defaultkey / flags / bestblock --------------------------------------

    #[test]
    fn defaultkey_shape_is_checked() {
        // The value is a size-prefixed CPubKey (pubkey.h:128-134).
        let mut ok = vec![0x21u8, 0x02];
        ok.extend_from_slice(&[1u8; 32]);
        assert!(parse_records(&[rec("defaultkey", b"", &ok)], &P).is_ok());
        let bad = vec![0x05u8, 0x00, 0x00];
        assert_eq!(
            parse_records(&[rec("defaultkey", b"", &bad)], &P).unwrap_err(),
            ImportError::MalformedRecord {
                rtype: "defaultkey"
            }
        );
    }

    #[test]
    fn flags_needs_eight_bytes() {
        assert!(parse_records(&[rec("flags", b"", &0u64.to_le_bytes())], &P).is_ok());
        assert_eq!(
            parse_records(&[rec("flags", b"", &[1, 2])], &P).unwrap_err(),
            ImportError::MalformedRecord { rtype: "flags" }
        );
    }

    #[test]
    fn bestblock_tip_is_a_header_hint() {
        let h = [7u8; 32];
        // Core's CBlockLocator writes the 4-byte stream version BEFORE
        // the count (primitives/block.h:127-134); skip it, read N=1.
        let mut v = 1i32.to_le_bytes().to_vec();
        v.push(1);
        v.extend_from_slice(&h);
        let file = parse_records(&[rec("bestblock", b"", &v)], &P)
            .expect("ok")
            .0;
        let bh = Hash256::from_stored(h).to_display_hex();
        assert_eq!(file.header.best_block_hash.as_deref(), Some(bh.as_str()));
        assert_eq!(file.header.best_block_height, -1);
        assert!(file.header.best_block_time.is_none());
        // The version-less layout is not Core's: the first four bytes are
        // read as the version and what remains is no locator.
        let mut v = vec![1u8];
        v.extend_from_slice(&h);
        let file = parse_records(&[rec("bestblock", b"", &v)], &P)
            .expect("ok")
            .0;
        assert!(file.header.best_block_hash.is_none());
    }

    // ---- birthday -------------------------------------------------------------

    #[test]
    fn birthday_is_earliest_time_above_one() {
        let s1 = scalar(0x40);
        let s2 = scalar(0x41);
        let tm = |t: i64| {
            let mut v = Vec::new();
            v.extend_from_slice(&1i32.to_le_bytes());
            v.extend_from_slice(&t.to_le_bytes());
            v
        };
        let mk = |s: &[u8; 32], t: i64| {
            let pk = pk_field(&pubkey_of(s, true));
            vec![
                rec("key", &pk, &key_value(s, true, true)),
                rec("keymeta", &pk, &tm(t)),
            ]
        };
        let recs: Vec<_> = mk(&s1, 1_600_000_000)
            .into_iter()
            .chain(mk(&s2, 1_650_000_000))
            .chain(mk(&scalar(0x42), 1)) // unknown time — excluded
            .collect();
        let (file, _, _) = parse_records(&recs, &P).expect("ok");
        let times: Vec<i64> = file
            .keys
            .iter()
            .map(|k| k.time)
            .filter(|&t| t > 1)
            .collect();
        let b = super::super::birthday::birthday_from_times(&times).expect("birthday");
        assert_eq!(b, 1_600_000_000 - 86_400);
        // All-unknown → none.
        let recs: Vec<_> = mk(&s1, 1).into_iter().chain(mk(&s2, 0)).collect();
        let (file, _, _) = parse_records(&recs, &P).expect("ok");
        let times: Vec<i64> = file
            .keys
            .iter()
            .map(|k| k.time)
            .filter(|&t| t > 1)
            .collect();
        assert!(super::super::birthday::birthday_from_times(&times).is_none());
    }

    /// Finding F3: a key WITHOUT `keymeta` makes the birthday unknown
    /// (full history), as Core does (walletdb.cpp:712-715) — even when
    /// the other keys carry times. With metadata on all keys the
    /// earliest time stands.
    #[test]
    fn a_key_without_keymeta_voids_the_birthday() {
        let s1 = scalar(0x43);
        let s2 = scalar(0x44);
        let tm = |t: i64| {
            let mut v = Vec::new();
            v.extend_from_slice(&1i32.to_le_bytes());
            v.extend_from_slice(&t.to_le_bytes());
            v
        };
        // Two keys, one without keymeta → the completeness flag is false.
        let recs: Vec<_> = vec![
            rec(
                "key",
                &pk_field(&pubkey_of(&s1, true)),
                &key_value(&s1, true, true),
            ),
            rec(
                "keymeta",
                &pk_field(&pubkey_of(&s1, true)),
                &tm(1_600_000_000),
            ),
            rec(
                "key",
                &pk_field(&pubkey_of(&s2, true)),
                &key_value(&s2, true, true),
            ),
        ];
        let (file, _fb, complete) = parse_records(&recs, &P).expect("ok");
        assert!(!complete, "a key without keymeta voids the birthday");
        assert_eq!(file.keys[0].time, 1_600_000_000);
        assert_eq!(file.keys[1].time, 1); // unknown time for the meta-less key
        // Both keys with keymeta → complete, and the earliest time stands.
        let recs: Vec<_> = vec![
            rec(
                "key",
                &pk_field(&pubkey_of(&s1, true)),
                &key_value(&s1, true, true),
            ),
            rec(
                "keymeta",
                &pk_field(&pubkey_of(&s1, true)),
                &tm(1_600_000_000),
            ),
            rec(
                "key",
                &pk_field(&pubkey_of(&s2, true)),
                &key_value(&s2, true, true),
            ),
            rec(
                "keymeta",
                &pk_field(&pubkey_of(&s2, true)),
                &tm(1_650_000_000),
            ),
        ];
        let (file, _fb, complete) = parse_records(&recs, &P).expect("ok");
        assert!(complete, "all keys have keymeta");
        let times: Vec<i64> = file
            .keys
            .iter()
            .map(|k| k.time)
            .filter(|&t| t > 1)
            .collect();
        let b = super::super::birthday::birthday_from_times(&times).expect("birthday");
        assert_eq!(b, 1_600_000_000 - 86_400);
    }

    // ---- the real fixture ------------------------------------------------------

    fn fixture_bytes() -> Vec<u8> {
        std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/wallet-regtest-plain.dat"
        ))
        .expect("fixture reads")
    }

    #[test]
    fn fixture_plain_wallet_round_trips() {
        let bytes = fixture_bytes();
        let file = parse_wallet_dat(&bytes, &P).expect("fixture parses");
        assert!(!file.keys.is_empty(), "the fixture has keys");
        // Every key's stored address is one of the addresses computed
        // from the keys themselves (no literal of anyone's wallet).
        let mut derived: Vec<String> = Vec::new();
        for k in &file.keys {
            let (payload, compressed) = wif_parse(k.wif.as_str(), &P).expect("wif decodes");
            let pk32: [u8; 32] = payload.as_slice().try_into().expect("32");
            let pk = pubkey_of(&pk32, compressed);
            derived.push(
                Address::p2pkh(Hash160::from_stored(hash160(&pk)))
                    .display(&P)
                    .to_string(),
            );
        }
        for k in &file.keys {
            assert!(derived.contains(&k.address), "key address self-consistent");
        }
        // Finding F2 on the real file: the address-book entries come from
        // compact-prefixed name records — each address is a clean 34-char
        // regtest address (no length byte in front) and one of the
        // wallet's own addresses.
        let bdb = read_main(&bytes).expect("fixture is a valid bdb");
        for (k, _v) in &bdb.records {
            if k.as_slice() == [4u8, b'n', b'a', b'm', b'e'] {
                let n = k[5] as usize;
                let addr = std::str::from_utf8(&k[6..6 + n]).expect("ascii address");
                assert_eq!(addr.len(), 34, "the name address is 34 characters");
                assert!(
                    addr.bytes().all(|b| b.is_ascii_alphanumeric()),
                    "no length byte in front of the address"
                );
                assert!(
                    file.keys.iter().any(|kk| kk.address == *addr),
                    "the name record's address belongs to the wallet"
                );
            }
        }
        let res = import_wallet_dat(&bytes, &P).expect("fixture imports");
        // import_file books only NON-empty labels: a key whose
        // address-book entry came from a `purpose` record (or an empty
        // `name`) is marked Label but carries no label line — as the
        // dump path does.
        let nonempty = file
            .keys
            .iter()
            .filter(|k| k.label.as_deref().is_some_and(|l| !l.is_empty()))
            .count();
        assert_eq!(res.labels.len(), nonempty);
        // The import's HD state agrees with the parse.
        assert_eq!(res.hd.is_some(), file.hd.is_some());
        if let Some(hd) = &res.hd {
            assert!(!hd.accounts.is_empty());
        }
    }

    // ---- secrets never leak ---------------------------------------------------

    #[test]
    fn debug_and_errors_carry_no_secrets() {
        let s = scalar(0x50);
        let wif = wif_encode(&s, true, &P);
        let hex = hex_of(&s);
        // Filled Debug output.
        let (file, _, _) = parse_records(&[key_rec(&s, true, true)], &P).expect("ok");
        let dbg = format!("{file:?}");
        assert!(!dbg.contains(&wif), "wif in DumpKey Debug");
        assert!(!dbg.contains(&hex), "hex in DumpFile Debug");
        // Error texts never carry content either.
        let other = scalar(0x51);
        let v = key_value(&s, true, false);
        let e =
            parse_records(&[rec("key", &pk_field(&pubkey_of(&other, true)), &v)], &P).unwrap_err();
        let et = format!("{e}");
        assert!(!et.contains(&wif));
        assert!(!et.contains(&hex));
    }

    /// Finding F6: the private scalar rides in `Zeroizing` end to end —
    /// `ParsedKey.scalar` (and the HD-check vec) hold
    /// `Zeroizing<[u8; 32]>`, moved on, never copied plain.
    #[test]
    fn parsed_key_scalar_holds_in_zeroizing() {
        // Type-level: the field IS Zeroizing<[u8; 32]>.
        fn _holds(z: &Zeroizing<[u8; 32]>) {
            let _ = z;
        }
        let s = scalar(0x60);
        let (key, value) = key_rec(&s, true, true);
        // key = <3>"key"<pk_field>: pass the field, not the type prefix.
        let parsed = parse_key_record(&key[4..], &value).expect("ok");
        _holds(&parsed.scalar);
        assert_eq!(&parsed.scalar[..], &s[..]);
        // Through the importer: the WIF re-parses to the same scalar.
        let file = parse_records(&[key_rec(&s, true, true)], &P).expect("ok").0;
        let (payload, compressed) = wif_parse(file.keys[0].wif.as_str(), &P).expect("wif");
        assert_eq!(payload.as_slice(), &s[..]);
        assert!(compressed);
    }

    fn hex_of(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    // ---- hostile compact lengths (finding F1) ----------------------------------

    /// A compact length of 2^64-1 (`0xFF` + eight 0xFF), 2^32-1
    /// (`0xFE` + four 0xFF) or one more than the bytes available must
    /// yield an error or a skipped record — never a panic (finding F1:
    /// the old `c + n` overflowed on these; in this debug build the
    /// overflow panics, so the table was red before the fix).
    #[test]
    fn hostile_compact_lengths_never_panic() {
        let seed16 = &seed_of(WORDS, "")[..16];
        let id = sha256d(seed16);
        // A valid hdchain head (version 1 + id + fCrypted 0 + the seed)
        // so the hostile length lands in the mnemonic field.
        let hd_head = {
            let mut h = 1i32.to_le_bytes().to_vec();
            h.extend_from_slice(&id);
            h.push(0);
            h.push(16);
            h.extend_from_slice(seed16);
            h
        };
        let tail: [u8; 20] = [7u8; 20];
        let shapes: [(&str, Vec<u8>); 3] = [
            ("2^64-1", {
                let mut p = vec![0xFFu8];
                p.extend([0xFFu8; 8]);
                p
            }),
            ("2^32-1", {
                let mut p = vec![0xFEu8];
                p.extend([0xFFu8; 4]);
                p
            }),
            ("len+1", {
                let mut p = vec![21u8];
                p.extend([7u8; 20]);
                p
            }),
        ];
        let meta1 = {
            let mut m = 1i32.to_le_bytes().to_vec();
            m.extend_from_slice(&1_650_000_000i64.to_le_bytes());
            m
        };
        for (what, pre) in &shapes {
            // cscript value <len><script>: fatal → typed error.
            let mut v = pre.clone();
            v.extend(tail);
            assert!(
                matches!(
                    parse_records(&[rec("cscript", &[9u8; 20], &v)], &P),
                    Err(ImportError::MalformedRecord { rtype: "cscript" })
                ),
                "cscript {what}"
            );
            // watchmeta extra <len><script>: broken → skipped, not fatal.
            let mut v = pre.clone();
            v.extend(tail);
            assert!(
                parse_records(&[rec("watchmeta", &v, &meta1)], &P).is_ok(),
                "watchmeta {what}"
            );
            // name extra <len><addr>: broken → skipped, not fatal.
            let mut v = pre.clone();
            v.extend(tail);
            let mut label = vec![5u8];
            label.extend_from_slice(b"alice");
            assert!(
                parse_records(&[rec("name", &v, &label)], &P).is_ok(),
                "name {what}"
            );
            // hdchain mnemonic <len><words>: fatal → HdCorrupt.
            let mut v = hd_head.clone();
            v.extend_from_slice(pre);
            v.extend(tail);
            assert!(
                matches!(
                    parse_records(&[rec("hdchain", b"", &v)], &P),
                    Err(ImportError::HdCorrupt)
                ),
                "hdchain {what}"
            );
            // bestblock value <version><len><hashes>: hint drops to None.
            let mut v = 1i32.to_le_bytes().to_vec();
            v.extend_from_slice(pre);
            v.extend(tail);
            assert!(
                parse_records(&[rec("bestblock", b"", &v)], &P).is_ok(),
                "bestblock {what}"
            );
            // key value <len><DER>: fatal → KeyCorrupt.
            let mut v = pre.clone();
            v.extend(tail);
            assert!(
                matches!(
                    parse_records(
                        &[rec("key", &pk_field(&pubkey_of(&scalar(0x71), true)), &v)],
                        &P
                    ),
                    Err(ImportError::KeyCorrupt)
                ),
                "key {what}"
            );
            // defaultkey value <len><pubkey>: fatal → MalformedRecord.
            let mut v = pre.clone();
            v.extend(tail);
            assert!(
                matches!(
                    parse_records(&[rec("defaultkey", b"", &v)], &P),
                    Err(ImportError::MalformedRecord {
                        rtype: "defaultkey"
                    })
                ),
                "defaultkey {what}"
            );
            // keymeta value path-count: broken → the key has no metadata.
            let mut v = 12i32.to_le_bytes().to_vec();
            v.extend([0u8; 4]); // fingerprint
            v.extend_from_slice(pre);
            v.extend(tail);
            assert!(
                parse_records(&[rec("keymeta", &[9u8; 20], &v)], &P).is_ok(),
                "keymeta {what}"
            );
            // hdpubkey extra <len><pubkey>: broken → excluded, not fatal.
            let mut v = pre.clone();
            v.extend(tail);
            assert!(
                parse_records(&[rec("hdpubkey", &v, b"")], &P).is_ok(),
                "hdpubkey {what}"
            );
        }
        // A hostile TYPE prefix itself: unknown record, never a panic.
        let mut k = vec![0xFFu8];
        k.extend([0xFFu8; 8]);
        k.extend_from_slice(b"key");
        k.extend([7u8; 20]);
        assert!(parse_records(&[(k, Zeroizing::new(vec![7u8; 8]))], &P).is_ok());
    }

    /// A small length written the long way reads the bytes AFTER the
    /// prefix byte (finding F5: the old 0xFF arm ate the prefix byte
    /// too): 0xFF + 8 bytes encoding 3 is a count of 3.
    #[test]
    fn long_written_small_length_reads_after_the_prefix() {
        let (h1, h2, h3) = ([11u8; 32], [12u8; 32], [13u8; 32]);
        let mut v = 1i32.to_le_bytes().to_vec(); // locator stream version
        v.extend_from_slice(&[0xFFu8, 3, 0, 0, 0, 0, 0, 0, 0]); // N = 3
        v.extend_from_slice(&h1);
        v.extend_from_slice(&h2);
        v.extend_from_slice(&h3);
        let file = parse_records(&[rec("bestblock", b"", &v)], &P)
            .expect("ok")
            .0;
        assert_eq!(
            file.header.best_block_hash.as_deref(),
            Some(Hash256::from_stored(h1).to_display_hex().as_str())
        );
        // The 0xFE arm (4 bytes after the prefix) agrees.
        let mut v = 1i32.to_le_bytes().to_vec();
        v.extend_from_slice(&[0xFEu8, 1, 0, 0, 0]); // N = 1
        v.extend_from_slice(&h1);
        let file = parse_records(&[rec("bestblock", b"", &v)], &P)
            .expect("ok")
            .0;
        assert_eq!(
            file.header.best_block_hash.as_deref(),
            Some(Hash256::from_stored(h1).to_display_hex().as_str())
        );
    }

    // ---- proptest: mutations never panic --------------------------------------

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 2000,
            max_shrink_iters: 20,
            ..ProptestConfig::default()
        })]
        #[test]
        fn fixture_record_mutations_never_panic(mutation in any::<u64>()) {
            let bytes = fixture_bytes();
            let bdb = read_main(&bytes).expect("fixture is a valid bdb");
            let mut records = bdb.records.clone();
            if !records.is_empty() {
                // SplitMix64 for deterministic picks from the mutation seed.
                let mut x = mutation.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut pick = |n: usize| {
                    x = x.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    (x >> 32) as usize % n.max(1)
                };
                let ri = pick(records.len());
                let which = pick(2); // 0 = mutate the key, 1 = the value
                if which == 0 {
                    let off = pick(records[ri].0.len().max(1));
                    if off < records[ri].0.len() {
                        records[ri].0[off] = (mutation >> (8 * (off % 8))) as u8;
                    }
                } else {
                    let off = pick(records[ri].1.len().max(1));
                    if off < records[ri].1.len() {
                        records[ri].1[off] = (mutation >> (8 * (off % 8))) as u8;
                    }
                }
            }
            // Must return a Result — Ok or Err — never panic.
            let _ = parse_records(&records, &P);
        }
    }
}
