//! A Core `wallet.dat` file becomes an import (card P7-W1b; P7-W1c opens
//! the encrypted files too).
//!
//! Pure conversion — whole file in, values out. No file access, no
//! network. The file is untrusted input: every read is a bounds-checked
//! slice and every malformed record yields a typed [`ImportError`] —
//! never a panic (AGENTS rule 5/8).
//!
//! ## What this file does
//!
//! [`parse_wallet_dat`] reads the `main` sub-database with the bdb reader
//! and classifies every record by its compact-size-prefixed type string
//! (Core's `DBKeys`, walletdb.cpp:27-55). Records this importer turns into
//! data — `key`, `ckey`, `keymeta`, `hdchain`, `chdchain`, `hdpubkey`,
//! `cscript`, `name`, `purpose`, `bestblock`/`bestblock_nomerkle`,
//! `minversion`, `defaultkey`, `watchmeta` — are parsed; the rest of
//! Core's list (`mkey` is parsed for the encrypted path; `pool`, `tx`,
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
//! - plain `key` records beside crypted ones, `ckey` or `chdchain`
//!   ([`ImportError::MixedKeyCkey`] — checked before the encrypted case so
//!   the more specific diagnosis wins);
//! - any `wkey` record ([`ImportError::Wkey`]; Core actually warns and
//!   continues — this importer refuses, per the card);
//! - an encrypted file (it holds a `ckey` or a `chdchain`; an `mkey` alone
//!   encrypts nothing, as in Core) with NO `mkey` record — Core's
//!   CheckCrypto cannot unlock an empty master-key map
//!   (crypter.cpp:237-300), so the only honest answer is
//!   [`ImportError::WrongPassword`];
//! - an `mkey` record with an unsupported derivation method
//!   ([`ImportError::UnsupportedMethod`]; method 0 only), a duplicate
//!   `nID` ([`ImportError::DuplicateMkey`], walletdb.cpp:406-409) or an
//!   unusable iteration count ([`ImportError::BadKdfIterations`]: 0, or
//!   above 100,000,000 for all of them together — a crafted file must not
//!   hang the app); refused before any SHA runs, like more than 16 `mkey`
//!   records;
//! - a password that opens no master key ([`ImportError::WrongPassword`]
//!   — one error for a wrong password, bad padding and a key that does
//!   not match its public key, the way Core's Unlock just fails);
//! - a `key` record whose private key will not parse
//!   ([`ImportError::KeyCorrupt`]), whose derived public key does not match
//!   the stored one ([`ImportError::KeyPubkeyMismatch`] — the point is
//!   always derived and compared, also when the stored hash is present), or
//!   whose stored 32-byte hash does not equal `Hash(pubkey || privkey)`
//!   ([`ImportError::KeyHashMismatch`]) — Core calls all three CORRUPT;
//!   the same two errors cover a `ckey` whose crypted scalar will not
//!   decrypt to a matching key (P7-W1c — one failing key is a damaged
//!   file, never a partial import);
//! - a damaged `hdchain`/`chdchain` ([`ImportError::HdCorrupt`]: wrong
//!   version, seed that does not match its stored id, truncated value, or
//!   a crypted field that will not decrypt, a counter past
//!   `MAX_DERIVATION_INDEX` as in a dump, an account above 255) — Core
//!   calls `hdchain` a key type (IsKeyType, walletdb.cpp:614-618) and
//!   aborts;
//! - a file without any private key ([`ImportError::NoPrivateKeys`]);
//! - a needed record with a broken shape (`minversion` not 4 bytes, a
//!   `defaultkey` whose public key will not parse, a `flags` record that is
//!   not 8 bytes, an `mkey` whose value is truncated) —
//!   [`ImportError::MalformedRecord`]. Core treats
//!   `defaultkey` as fatal too (walletdb.cpp:464-473) and maps `flags`
//!   failures to `TOO_NEW`; refusing with the specific reason is the
//!   stricter reading.
//!
//! Records the importer discards are never refused for breakage (Core
//! warns and continues for them): a broken `keymeta` simply means the key
//! has no metadata (time 1 = unknown), a broken `hdpubkey` is left out (the
//! words still regenerate its key), a broken `watchmeta` means the script
//! has no time. A readable `hdpubkey` whose key the stored seed does not
//! give under any coin type Core has used ([`COIN_TYPES`]), or one without
//! any `hdchain`, is refused ([`ImportError::HdCorrupt`]): its private key
//! is nowhere in the file. (Core itself throws without a chain, and signs
//! with a wrong key for a mismatch; CWallet::GetKey, wallet.cpp:452-477.)
//!
//! ## Keys
//!
//! The scalar comes out of the CPrivKey DER (the 214-byte compressed and
//! 279-byte uncompressed forms, key.h COMPRESSED_SIZE / SIZE): at offset
//! `3 + lenform` the body is `0x02 0x01 0x01 0x04 <oslen> <octets>`, the
//! octets left-padded back to 32 bytes (W0 P2). Compression follows the
//! record's public-key header (02/03 = compressed, 04 = uncompressed).
//!
//! A `ckey` record (encrypted wallet) carries the same public key in its
//! record key and, in its value, the 32-byte scalar AES-256-CBC-encrypted
//! (48 bytes on disk, exactly 32 out): the IV is the first 16 bytes of
//! the public key's `GetHash()` — and CPubKey's GetHash is the FULL
//! SHA-256d, not the Hash160 (pubkey.h:156-159; crypter.cpp:175, where
//! DecryptKey passes it as nIV and DecryptSecret copies the first 16
//! bytes). The derived point must equal the stored public key for EVERY
//! key (crypter.cpp:179-183, DecryptKey).
//!
//! In an encrypted file the master key is chosen from the `mkey` records
//! in ascending `nID` (Core's Unlock walk, wallet.cpp:741-769): each
//! record's password-derived key decrypts its crypted blob to the STORED
//! master (wallet.cpp:754), and that master must open the first `ckey`
//! with a matching public key; the first record that does counts, none
//! does → [`ImportError::WrongPassword`]. Without a `ckey` the master must
//! open the `chdchain` instead (DecryptHDChain, crypter.cpp:260-272).
//!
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
//! An `hdchain` record stores the BIP39 words, the passphrase and the
//! 64-byte seed it derives; a `chdchain` record stores the same shape
//! with the three fields encrypted by EncryptSecret under the master
//! key, each with the chain id as nIV (crypter.cpp:411, 430-434,
//! 463, 486-491): the IV is the first 16 bytes of the 32-byte chain id
//! for all three fields — the decrypted seed's double SHA-256 must equal
//! the id (crypter.cpp:471), and an empty mnemonic or passphrase is
//! stored as an empty (not encrypted) blob (crypter.cpp:430-434, 486-492).
//! The importer turns either into an [`HdSection`] — and lets
//! `import_file`'s cross-checks run — only if both hold: (A) the words +
//! passphrase reproduce the stored seed byte for byte, and (B) the
//! seed-derived public key of at least one first-account `hdpubkey` or
//! `key` record matches a stored public key. Otherwise the keys are
//! imported singly (the section stays `None`) and the result says so with
//! a warning line. An empty words field is allowed (the fallback then
//! says the keys were imported singly).
//!
//! An HD key has no `key` record: Core keeps its public key (`hdpubkey`)
//! and derives the private one when it needs it (CWallet::GetKey). The
//! importer derives every one of them as well and treats it like a dump
//! line (Core's dumpwallet writes them all): its label, its time and its
//! `hdkeypath` count, and `import_file` then leaves out the ones the words
//! regenerate and keeps the others. Without usable words every HD key is
//! therefore still imported, as a key of its own.
//!
//! ## Birthday
//!
//! The earliest `keymeta` time of every key (HD keys included) drives the
//! birthday through the shared `birthday_from_times`, as the dump path does.
//! A key whose time is unknown (no `keymeta`, or a time of 1 or less, which
//! is what Core writes for an imported private key) counts as 1: the whole
//! history is scanned, exactly as Core does (UpdateTimeFirstKey,
//! wallet.cpp:649-658; walletdb.cpp:712-715). A `bestblock` record is a hint
//! only (its tip hash lands in the header; a block locator carries no
//! height).
//!
//! ## Secrets
//!
//! Every secret rides in `Zeroizing` (`DumpKey.wif`, the section's
//! `passphrase`/`seed`, `Mnemonic` itself, and in an encrypted file the
//! KDF work buffer, the derived master key and every decrypted scalar —
//! `wallet_crypt`); the AES key schedule is wiped on drop (the `zeroize`
//! feature of aes 0.9.3). No `Debug`, `Display` or error text prints one,
//! and nothing here logs (rule 8).

use std::collections::{BTreeMap, BTreeSet};

use bitcoin::bip32::{ChildNumber, Xpriv};
use zeroize::Zeroizing;

use crate::keys::{Keychain, MAX_DERIVATION_INDEX, Mnemonic};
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
use super::wallet_crypt::{MAX_KDF_ROUNDS, decrypt_cbc, derive_master_key};

/// The newest feature this build knows — Core's `FEATURE_LATEST =
/// FEATURE_HD` (wallet.h:136). A `minversion` above it makes Core return
/// `TOO_NEW` before touching any record.
const FEATURE_LATEST: i32 = 120_200;

/// At most 16 `mkey` records (Core writes one).
const MAX_MKEYS: usize = 16;
/// The BIP44 coin types Core's chains have used: 200 (mainnet), 10226
/// (mainnet in the 1.3.15.99 build of 2021), 10227 (testnet, and some devnet
/// builds), 1 (testnet before 2021, devnet, regtest), 5 (Dash, whose code it
/// comes from). Core's `-extcoinindex` can set any. A key of another type is
/// the same wallet's all the same: Core only needs the option again.
const COIN_TYPES: [u32; 5] = [200, 10_226, 10_227, 1, 5];
/// The highest HD account read (Core uses account 0 only).
const MAX_ACCOUNT: u32 = 255;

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

/// The records whose value nothing here reads: the transactions (nearly all
/// of a big file) and the pre-generated key list. They are left out while the
/// file is walked, so a 2 GB wallet costs what its keys cost.
fn unneeded(key: &[u8]) -> bool {
    matches!(
        split_type(key),
        Some((
            "tx" | "pool" | "destdata" | "g_object" | "acentry" | "aentry",
            _
        ))
    )
}

/// Read a whole `wallet.dat` and classify its records into the same
/// [`DumpFile`] a dump file gives. Pure: no file access happens here.
///
/// `password` is the wallet's password for an encrypted file (an empty
/// string for a plain one — it is only consulted when the file carries
/// crypted records) and is used byte for byte, exactly as Core feeds the
/// passphrase (no normalisation of any kind). `on_progress` reports the
/// completed SHA-512 round count during the (slow) key derivation;
/// returning `false` cancels with [`ImportError::Cancelled`].
pub fn parse_wallet_dat(
    bytes: &[u8],
    params: &Params,
    password: &str,
    on_progress: impl FnMut(u32) -> bool,
) -> Result<DumpFile, ImportError> {
    let file = read_main(bytes, unneeded)?;
    Ok(parse_records(&file.records, params, password, on_progress)?.0)
}

/// Does this `wallet.dat` need a password? (P7-W2: the restore arm asks
/// BEFORE the import runs, so a caller that has no password can refuse a
/// crypted file with the honest "it needs a password" instead of burning
/// the KDF rounds and surfacing "wrong password" — the importer treats an
/// empty password as just another wrong one.)
///
/// Same test the importer applies (the `encrypted` classification in
/// `parse_records`): a well-formed `ckey` or `chdchain` record. An `mkey`
/// alone encrypts nothing (Core's IsCrypted isn't set by one).
/// The bdb structure is read (bounds-checked, no KDF) — a file that is
/// not a Berkeley DB 4.8 environment fails here with the same typed
/// error the import would fail with, so the arm never reads twice.
pub fn wallet_dat_is_encrypted(bytes: &[u8]) -> Result<bool, ImportError> {
    let file = read_main(bytes, unneeded)?;
    Ok(file.records.iter().any(|(k, _)| {
        matches!(
            split_type(k),
            Some((t, _)) if t == "ckey" || t == "chdchain"
        )
    }))
}

/// The warning for a file that Core had not closed (see
/// [`BdbFile::flushed`](super::bdb::BdbFile)): what Core wrote last can sit
/// in its log only.
pub const COPIED_WHILE_OPEN: &str = "Raptoreum Core had this file open when it was copied, so its newest keys can be missing. Close Raptoreum Core and import the file again to be sure.";

/// The full `wallet.dat` import (plain AND encrypted wallets): parse, then
/// run the shared ingest half of every importer. The birthday's time set
/// is every key's time (1 = unknown = full history, as Core); a `bestblock`
/// record is a hint only. `password` and `on_progress` are forwarded to
/// [`parse_wallet_dat`] (see it).
pub fn import_wallet_dat(
    bytes: &[u8],
    params: &Params,
    password: &str,
    on_progress: impl FnMut(u32) -> bool,
) -> Result<ImportResult, ImportError> {
    let file = read_main(bytes, unneeded)?;
    let (dump, fallback) = parse_records(&file.records, params, password, on_progress)?;
    if dump.keys.is_empty() && dump.hd.is_none() {
        return Err(ImportError::NoPrivateKeys);
    }
    // One unknown time (1) means the whole history, whatever the others
    // say: an imported private key carries exactly that in Core.
    let times: Vec<i64> = dump.keys.iter().map(|k| k.time).collect();
    let mut result = super::dumpwallet::import_file(&dump, params, &times)?;
    if !file.flushed {
        result.warnings.push(COPIED_WHILE_OPEN.to_string());
    }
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
/// reason when an `hdchain` was present but could not be trusted).
///
/// `password` and `on_progress` serve the encrypted path (P7-W1c); a
/// plain file never touches them (module docs).
///
/// Public within the crate so the tests can feed synthetic record lists
/// without synthesising a Berkeley DB file.
pub(crate) fn parse_records(
    records: &[(Vec<u8>, Zeroizing<Vec<u8>>)],
    params: &Params,
    password: &str,
    mut on_progress: impl FnMut(u32) -> bool,
) -> Result<(DumpFile, Option<HdFallback>), ImportError> {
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
    // the more specific mixed diagnosis — it wins over the encrypted
    // classification, which is not an error anymore (P7-W1c opens those
    // files).
    let has = |t: &str| recs.iter().any(|r| r.ty == t && !r.unknown);
    if has("wkey") {
        return Err(ImportError::Wkey);
    }
    // P6-X147: an `mkey` alone encrypts nothing (Core's IsCrypted isn't set
    // by one): such a file's keys are plain `key` records.
    let encrypted = has("ckey") || has("chdchain");
    if encrypted && has("key") {
        return Err(ImportError::MixedKeyCkey);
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

    // keys: the full parse (all sub-checks are fatal in Core). An
    // encrypted file's keys come from `ckey` records (P7-W1c); a plain
    // file's from `key` records — the two never mix (refused above).
    let mut parsed_keys: Vec<ParsedKey> = Vec::new();
    // Each key record's record-key extra (the size-prefixed public key) —
    // the keymeta lookup key; kept beside each parsed key.
    let mut key_extras: Vec<&[u8]> = Vec::new();
    // The master key, when the file is encrypted (P7-W1c): chosen by
    // walking the `mkey` records in ascending nID, as Core's Unlock does
    // (wallet.cpp:741-769). Each record's password-derived key decrypts
    // its crypted blob to the stored master, and that master must open
    // the first `ckey` with a matching public key; the first record that
    // does counts. None does — WrongPassword (one error for a wrong
    // password, bad padding and a non-matching key, the way Core's Unlock
    // just fails).
    let master: Option<Zeroizing<[u8; 32]>> = if !encrypted {
        None
    } else {
        let mut mkeys: Vec<MasterKeyRecord> = Vec::new();
        // All records together stay under the cap for one: a wrong password
        // tries every one of them.
        let mut rounds: u32 = 0;
        for r in &recs {
            if r.ty == "mkey" && !r.unknown {
                let mk = parse_mkey_record(r)?;
                if mkeys.len() == MAX_MKEYS {
                    return Err(ImportError::MalformedRecord { rtype: "mkey" });
                }
                rounds = rounds.saturating_add(mk.iterations);
                if rounds > MAX_KDF_ROUNDS {
                    return Err(ImportError::BadKdfIterations { iterations: rounds });
                }
                // Core aborts on a duplicate nID (walletdb.cpp:406-409).
                if mkeys.iter().any(|m| m.id == mk.id) {
                    return Err(ImportError::DuplicateMkey { id: mk.id });
                }
                mkeys.push(mk);
            }
        }
        mkeys.sort_by_key(|m| m.id);
        if mkeys.is_empty() {
            // Crypted material but no master-key record: Core's
            // CheckCrypto cannot unlock an empty mapMasterKeys
            // (crypter.cpp:237-300) — the load fails, and the only
            // honest typed answer is WrongPassword (module docs).
            return Err(ImportError::WrongPassword);
        }
        let first_ckey = recs.iter().find(|r| r.ty == "ckey" && !r.unknown);
        let chdchain = recs.iter().find(|r| r.ty == "chdchain" && !r.unknown);
        let mut chosen: Option<Zeroizing<[u8; 32]>> = None;
        for mk in &mkeys {
            let (key, iv) = derive_master_key(
                password.as_bytes(),
                &mk.salt,
                mk.iterations,
                &mut on_progress,
            )?;
            // Core's Unlock decrypts the mkey's OWN crypted blob first
            // (wallet.cpp:754): the stored 32-byte master, AES-256-CBC
            // under the derived key AND derived IV — the IV comes from
            // the same SHA loop (crypter.cpp:39-48), so the blob has NO
            // random prefix. Failure means "try another master key".
            let blob = match decrypt_cbc(&key, &iv, &mk.crypted_key) {
                Some(p) if p.len() == 32 => p,
                _ => continue,
            };
            // P7-W1-R (review): the candidate rides `Zeroizing` from the
            // decryption on — wiped on the `continue` paths as well, not
            // only when it is chosen.
            let master: Zeroizing<[u8; 32]> = match blob.as_slice().try_into() {
                Ok(m) => Zeroizing::new(m),
                Err(_) => continue,
            };
            // And THAT master — not the KDF key — must open the stored
            // crypted keys (wallet.cpp:756-757 passes the decrypted
            // _vMasterKey into CheckCrypto → DecryptKey): the FIRST ckey
            // decides (card point 3; crypter.cpp:170-183). Without one it is
            // the HD chain's turn (crypter.cpp:260-272).
            let opens = match (first_ckey, chdchain) {
                (Some(ck), _) => ckey_opens(&master, ck.extra, ck.value),
                (None, Some(hd)) => parse_hdchain_value(hd.value, Some(&master)).is_ok(),
                (None, None) => true,
            };
            if !opens {
                continue;
            }
            chosen = Some(master);
            break;
        }
        Some(chosen.ok_or(ImportError::WrongPassword)?)
    };

    if let Some(master) = &master {
        for r in &recs {
            if r.ty != "ckey" || r.unknown {
                continue;
            }
            // One failing key is a damaged file — never a partial import
            // (card point 4): every ckey must decrypt to its public key.
            parsed_keys.push(decrypt_ckey_record(master, r.extra, r.value)?);
            key_extras.push(r.extra);
        }
    } else {
        for r in &recs {
            if r.ty != "key" || r.unknown {
                continue;
            }
            parsed_keys.push(parse_key_record(r.extra, r.value)?);
            key_extras.push(r.extra);
        }
    }

    let mut keys: Vec<DumpKey> = Vec::new();
    // (scalar, compressed) — for the HD check (B). The scalar rides in
    // Zeroizing (finding F6: this vec was plain `[u8; 32]` before).
    let mut key_scalars: Vec<(Zeroizing<[u8; 32]>, bool)> = Vec::new();
    // The public keys that came with a private key of their own: an
    // `hdpubkey` for one of them adds nothing.
    let mut stored: BTreeSet<Vec<u8>> = BTreeSet::new();
    for (parsed, extra) in parsed_keys.into_iter().zip(&key_extras) {
        let m = meta.get(&extra[..]);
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
        stored.insert(parsed.pubkey);
        key_scalars.push((parsed.scalar, parsed.compressed));
    }

    // cscript (+ watchmeta times): the script under its own hash. Core never
    // looks at the stored hash, and an unreadable record costs it that script
    // only (walletdb.cpp:476-484, 650-660): one broken record must not cost
    // every key in the file (P7-W3-f2-R M3).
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
        // value = <compact len><script>
        let Some((script, _rest)) =
            compact_size(r.value).and_then(|(n, c)| take_bytes(r.value, c, n))
        else {
            continue;
        };
        let script = script.to_vec();
        let h = hash160(&script);
        let address = Address::p2sh(Hash160::from_stored(h))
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

    // hdchain / chdchain + hdpubkey: the HD decision (card point 4).
    // P7-W1c: a `chdchain` (encrypted wallet) wins over a plain `hdchain`
    // record — Core's EncryptHDChain erases the plain one at encryption
    // time — and decrypts under the selected master key.
    let mut hdchain: Option<HdChain> = None;
    let stored_chain = |ty: &str| recs.iter().find(|r| r.ty == ty && !r.unknown);
    if let Some(r) = stored_chain("chdchain").or_else(|| stored_chain("hdchain")) {
        hdchain = Some(parse_hdchain_value(r.value, master.as_deref())?);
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

    hdpubs.retain(|p| !stored.contains(&p.pubkey));
    let scalars = match &hdchain {
        Some(chain) => hd_scalars(chain, &hdpubs, params)?,
        None if hdpubs.is_empty() => Vec::new(),
        None => return Err(ImportError::HdCorrupt),
    };
    for (p, (scalar, coin)) in hdpubs.iter().zip(&scalars) {
        let m = meta.get(&pubkey_key(&p.pubkey));
        let address = Address::p2pkh(Hash160::from_stored(hash160(&p.pubkey)))
            .display(params)
            .to_string();
        let (marker, label) = match names.get(&address) {
            Some(n) => (KeyMarker::Label, Some(n.value.clone())),
            None => (KeyMarker::Change, None),
        };
        keys.push(DumpKey {
            wif: Zeroizing::new(wif_encode(&scalar[..], true, params)),
            time: m.map(|m| m.time).unwrap_or(1),
            marker,
            label,
            address,
            hd_keypath: Some(format!(
                "m/44'/{}'/{}'/{}/{}",
                coin,
                p.account,
                u32::from(p.change != 0),
                p.index
            )),
            line: 0,
        });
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
        let mut acc = Zeroizing::new(Vec::with_capacity(pubk.len() + len));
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
/// moved on, never copied. A `ckey` decrypts into the same shape
/// (P7-W1c).
struct ParsedKey {
    scalar: Zeroizing<[u8; 32]>,
    compressed: bool,
    pubkey: Vec<u8>,
}

/// An `mkey` record (Core's `CMasterKey`, crypter.h:32-58). The record
/// key is `"mkey"` + `nID` u32 little-endian (the (string, int) pair
/// serialization, db.h:65-67); the value is
/// `vchCryptedKey (compact) + vchSalt (compact, exactly 8 bytes) +
/// nDerivationMethod u32 + nDeriveIterations u32 +
/// vchOtherDerivationParameters (compact — empty for method 0, whose
/// content is never used but whose presence is required)`.
struct MasterKeyRecord {
    /// `nID` — the key of Core's mapMasterKeys; ascending id is the
    /// Unlock walk order (wallet.cpp:741-769).
    id: u32,
    /// The crypted master key: the 32-byte master, AES-256-CBC under the
    /// derived key/IV (a healthy file stores 48 bytes; a wrong length
    /// simply fails to decrypt — "try another master key").
    crypted_key: Vec<u8>,
    /// The 8-byte KDF salt (`WALLET_CRYPTO_SALT_SIZE`, crypter.h:13).
    salt: [u8; 8],
    /// `nDeriveIterations` — 1..=MAX_KDF_ROUNDS after validation.
    iterations: u32,
}

/// Parse an `mkey` record (the layout above). Method 0 only; iteration
/// count 0 or above [`MAX_KDF_ROUNDS`] is refused (a crafted file must
/// not hang the app) — both BEFORE any SHA runs, as card point 2 asks.
fn parse_mkey_record(r: &Rec) -> Result<MasterKeyRecord, ImportError> {
    let bad = || ImportError::MalformedRecord { rtype: "mkey" };
    // The record key's extra is the 4-byte little-endian nID (db.h:65-67;
    // walletdb.cpp:399-402 reads it back as an unsigned int).
    let id = u32le(r.extra).ok_or_else(bad)?;
    // vchCryptedKey: <compact len><bytes>.
    let (kn, kc) = compact_size(r.value).ok_or_else(bad)?;
    let (blob, rest) = take_bytes(r.value, kc, kn).ok_or_else(bad)?;
    // vchSalt: <compact len><exactly 8 bytes>.
    let (sn, sc) = compact_size(rest).ok_or_else(bad)?;
    if sn != 8 {
        return Err(bad());
    }
    let (salt_b, rest) = take_bytes(rest, sc, 8).ok_or_else(bad)?;
    let mut salt = [0u8; 8];
    salt.copy_from_slice(salt_b);
    // nDerivationMethod u32 + nDeriveIterations u32 (crypter.h:50-52),
    // then vchOtherDerivationParameters: <compact len><bytes>.
    let method = u32le(rest).ok_or_else(bad)?;
    let iterations = u32le(&rest[4..]).ok_or_else(bad)?;
    let (on, oc) = compact_size(&rest[8..]).ok_or_else(bad)?;
    if take_bytes(&rest[8..], oc, on).is_none() {
        return Err(bad());
    }
    if method != 0 {
        return Err(ImportError::UnsupportedMethod { method });
    }
    if iterations == 0 || iterations > MAX_KDF_ROUNDS {
        return Err(ImportError::BadKdfIterations { iterations });
    }
    Ok(MasterKeyRecord {
        id,
        crypted_key: blob.to_vec(),
        salt,
        iterations,
    })
}

/// Does this master key open ONE ckey record — the first ckey decides
/// which master counts (card point 3)? The ckey is opened with its OWN
/// pubkey-derived IV ([`ckey_iv`]), never the KDF-derived one. Non-fatal
/// on purpose: a "no" just means "try the next master" (Core's Unlock
/// walks all of them). The full typed errors come out of
/// [`decrypt_ckey_record`] once a master is chosen.
fn ckey_opens(key: &[u8; 32], extra: &[u8], value: &[u8]) -> bool {
    let pubk = match pubkey_field(extra) {
        Some(p) if valid_pubkey_shape(p) => p,
        _ => return false,
    };
    let iv = ckey_iv(pubk);
    let (n, c) = match compact_size(value) {
        Some(t) => t,
        None => return false,
    };
    let ct = match take_bytes(value, c, n) {
        Some((s, _rest)) => s,
        None => return false,
    };
    let pt = match decrypt_cbc(key, &iv, ct) {
        Some(p) if p.len() == 32 => p,
        _ => return false,
    };
    let secp = Secp256k1::new();
    let secret = match SecretKey::from_slice(&pt[..]) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let pk = secp256k1::PublicKey::from_secret_key(&secp, &secret);
    let ser: Vec<u8> = if pubk[0] != 4 {
        pk.serialize().to_vec()
    } else {
        pk.serialize_uncompressed().to_vec()
    };
    ser == pubk
}

/// The IV for a crypted key record: the first 16 bytes of the public
/// key's `GetHash()` — the FULL SHA-256d of the stored public key in
/// DISPLAY byte order, NOT the Hash160 (pubkey.h:156-159; crypter.cpp:175
/// passes GetHash() as nIV and DecryptSecret copies the hash's raw first
/// 16 bytes, crypter.cpp:139-148 — this fork's uint256 keeps the digest
/// in display order, so those are the standard-order first 16 bytes).
/// This is NOT the KDF-derived IV: that one ciphers only the mkey's own
/// blob (crypter.cpp:39-48).
fn ckey_iv(pubk: &[u8]) -> [u8; 16] {
    let h = sha256d(pubk);
    let mut iv = [0u8; 16];
    iv.copy_from_slice(&h[..16]);
    iv
}

/// Decrypt ONE `ckey` record under the chosen master key (P7-W1c;
/// Core's DecryptKey, crypter.cpp:170-183). The IV is [`ckey_iv`] —
/// the first 16 bytes of the public key's `GetHash()`. 48 bytes in,
/// exactly 32 out; the derived point must equal the stored public key
/// (one failing key is a damaged file, never a partial import —
/// card point 4).
fn decrypt_ckey_record(
    key: &[u8; 32],
    extra: &[u8],
    value: &[u8],
) -> Result<ParsedKey, ImportError> {
    let secp = Secp256k1::new();
    let pubk = match pubkey_field(extra) {
        Some(p) if valid_pubkey_shape(p) => p,
        _ => return Err(ImportError::KeyCorrupt),
    };
    let compressed = pubk[0] != 4;
    let (n, c) = compact_size(value).ok_or(ImportError::KeyCorrupt)?;
    let ct = take_bytes(value, c, n).ok_or(ImportError::KeyCorrupt)?.0;
    let iv = ckey_iv(pubk);
    let pt = decrypt_cbc(key, &iv, ct).ok_or(ImportError::KeyCorrupt)?;
    if pt.len() != 32 {
        return Err(ImportError::KeyCorrupt);
    }
    let mut scalar = [0u8; 32];
    scalar.copy_from_slice(&pt[..]);
    let secret = SecretKey::from_slice(&scalar[..]).map_err(|_| ImportError::KeyCorrupt)?;
    let pk = secp256k1::PublicKey::from_secret_key(&secp, &secret);
    let ser: Vec<u8> = if compressed {
        pk.serialize().to_vec()
    } else {
        pk.serialize_uncompressed().to_vec()
    };
    if ser != pubk {
        return Err(ImportError::KeyPubkeyMismatch);
    }
    Ok(ParsedKey {
        scalar: Zeroizing::new(scalar),
        compressed,
        pubkey: pubk.to_vec(),
    })
}

/// An `hdchain`/`chdchain` value: dispatch on the fCrypted byte
/// (offset 36). fCrypted == 0 parses as a plain chain (the existing
/// path); anything else is a crypted chain that needs the selected
/// master key (P7-W1c — card point 5).
fn parse_hdchain_value(value: &[u8], master: Option<&[u8; 32]>) -> Result<HdChain, ImportError> {
    let bad = || ImportError::HdCorrupt;
    if i32le(value) != Some(1) {
        return Err(bad());
    }
    let f_crypted = *value.get(36).ok_or_else(bad)?;
    if f_crypted == 0 {
        return parse_hdchain(value);
    }
    parse_chdchain_crypted(&value[4..36], &value[37..], master.ok_or_else(bad)?)
}

/// The crypted `chdchain` (Core's CryptedHDChain, hdchain.h:180-216;
/// EncryptHDChain / DecryptHDChain, crypter.cpp:405-500). Same layout as
/// `hdchain` — `nVersion i32 + id uint256 + fCrypted u8` + payload —
/// but the seed, mnemonic and passphrase are each encrypted by
/// EncryptSecret under the master key WITH THE CHAIN ID AS nIV
/// (crypter.cpp:411, 430-434, 463, 486-491): the IV is the first 16
/// bytes of the 32-byte id for ALL three fields. The decrypted seed's
/// double SHA-256 must equal the id (crypter.cpp:471); an EMPTY
/// mnemonic or passphrase is stored as an empty (not encrypted) blob
/// (crypter.cpp:430-434, 486-492) and stays empty.
fn parse_chdchain_crypted(id: &[u8], p: &[u8], master: &[u8; 32]) -> Result<HdChain, ImportError> {
    let bad = || ImportError::HdCorrupt;
    let mut iv = [0u8; 16];
    iv.copy_from_slice(&id[..16]);
    // vchSeed: <compact len><crypted seed>.
    let (sn, sc) = compact_size(p).ok_or_else(bad)?;
    let sn = sn as usize;
    let ct = match take_bytes(p, sc, sn as u64) {
        Some((b, _rest)) => b,
        None => return Err(bad()),
    };
    let seed_b = decrypt_cbc(master, &iv, ct).ok_or_else(bad)?;
    if !(16..=64).contains(&seed_b.len()) {
        return Err(bad());
    }
    let seed = Zeroizing::new(seed_b.to_vec());
    if sha256d(&seed) != id[..] {
        return Err(bad());
    }
    let p = &p[sc + sn..]; // fits: the take above proved sc + sn <= p.len()
    // vchMnemonic: <compact len><crypted words> — or empty (allowed; the
    // fallback then says the keys were imported singly).
    let (mn, mc) = compact_size(p).ok_or_else(bad)?;
    let mnemonic = if mn == 0 {
        Zeroizing::new(String::new())
    } else {
        let ct = match take_bytes(p, mc, mn) {
            Some((b, _rest)) => b,
            None => return Err(bad()),
        };
        let words = decrypt_cbc(master, &iv, ct).ok_or_else(bad)?;
        Zeroizing::new(String::from_utf8_lossy(&words).into_owned())
    };
    let p = &p[mc + mn as usize..]; // fits: the take proved it (or mn == 0)
    // vchMnemonicPassphrase: same shape.
    let (pn, pc) = compact_size(p).ok_or_else(bad)?;
    let passphrase = if pn == 0 {
        Zeroizing::new(String::new())
    } else {
        let ct = match take_bytes(p, pc, pn) {
            Some((b, _rest)) => b,
            None => return Err(bad()),
        };
        let words = decrypt_cbc(master, &iv, ct).ok_or_else(bad)?;
        Zeroizing::new(String::from_utf8_lossy(&words).into_owned())
    };
    let p = &p[pc + pn as usize..]; // fits: the take proved it (or pn == 0)
    // mapAccounts: <compact N> + N × [account u32, external u32,
    // internal u32] — identical to the plain hdchain (hdchain.h
    // SERIALIZE_METHODS).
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
        if acct > MAX_ACCOUNT || ext > MAX_DERIVATION_INDEX || inner > MAX_DERIVATION_INDEX {
            return Err(bad());
        }
        accounts.insert(acct, (ext, inner));
    }
    Ok(HdChain {
        seed,
        mnemonic,
        passphrase,
        accounts,
    })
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
        if acct > MAX_ACCOUNT || ext > MAX_DERIVATION_INDEX || inner > MAX_DERIVATION_INDEX {
            return Err(bad());
        }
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
    // fingerprint [4] + child u32 BIG-endian + chainCode [32] + pubkey at
    // offset 41, pubkey.cpp:250-257) — + hdchainID + account + change.
    if value.len() < 4 + 1 + 74 + 32 + 8 {
        return None;
    }
    let (n, c) = compact_size(&value[4..])?;
    let n = n as usize;
    if n != 74 || c + n > value.len() - 4 {
        return None;
    }
    let ext = &value[4 + c..4 + c + n];
    let index = u32::from_be_bytes(ext[5..9].try_into().ok()?);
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

/// A public key as the record keys carry it (`CPubKey` on disk: a compact
/// size, then the bytes; pubkey.h:128-134). Both serialized lengths (33
/// and 65) fit the one-byte form.
fn pubkey_key(pubkey: &[u8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(1 + pubkey.len());
    k.push(pubkey.len() as u8);
    k.extend_from_slice(pubkey);
    k
}

/// A private key and the coin type it was found under.
type HdScalar = (Zeroizing<[u8; 32]>, u32);

/// The private key of every `hdpubkey`, in order, and the coin type it was
/// found under: derived from the stored seed at
/// `m/44'/coin'/account'/{0,1}/<index>` (any non-zero `nChangeIndex` is the
/// internal chain) as Core does on the fly (CWallet::GetKey,
/// wallet.cpp:452-477; CHDChain::DeriveChildExtKey, hdchain.cpp:156-197),
/// with the network's own coin type first and then the others Core has used
/// ([`COIN_TYPES`]). The derived public key must equal the stored one for
/// EVERY record — one that does not is a damaged file, never a partial
/// import. The unhardened parents are derived once per coin type, account
/// and chain and wiped at the end.
fn hd_scalars(
    chain: &HdChain,
    hdpubs: &[HdPubKey],
    params: &Params,
) -> Result<Vec<HdScalar>, ImportError> {
    if hdpubs.is_empty() {
        return Ok(Vec::new());
    }
    let secp = Secp256k1::new();
    let own = params.bip44_coin_type;
    let mut chains: Vec<(u32, Keychain)> = Vec::new();
    for coin in std::iter::once(own).chain(COIN_TYPES.into_iter().filter(|&c| c != own)) {
        let of_coin = Params {
            bip44_coin_type: coin,
            ..*params
        };
        let kc = Keychain::from_seed(&chain.seed, &of_coin).map_err(|_| ImportError::HdCorrupt)?;
        chains.push((coin, kc));
    }
    let mut parents: BTreeMap<(u32, u32, u32), Xpriv> = BTreeMap::new();
    let mut derive = || -> Option<Vec<HdScalar>> {
        let mut out = Vec::with_capacity(hdpubs.len());
        for p in hdpubs {
            if p.account > MAX_ACCOUNT {
                return None;
            }
            let change = u32::from(p.change != 0);
            let child = ChildNumber::from_normal_idx(p.index).ok()?;
            let mut found = None;
            for (coin, kc) in &chains {
                let at = (*coin, p.account, change);
                if let std::collections::btree_map::Entry::Vacant(slot) = parents.entry(at) {
                    let mut account = kc.derive_account(p.account).ok()?;
                    let parent =
                        account.derive_priv(&secp, &[ChildNumber::Normal { index: change }]);
                    account.private_key.non_secure_erase();
                    slot.insert(parent.ok()?);
                }
                let mut leaf = parents.get(&at)?.derive_priv(&secp, &[child]).ok()?;
                let pk = secp256k1::PublicKey::from_secret_key(&secp, &leaf.private_key);
                let scalar = Zeroizing::new(leaf.private_key.secret_bytes());
                leaf.private_key.non_secure_erase();
                if pk.serialize()[..] == p.pubkey[..] {
                    found = Some((scalar, *coin));
                    break;
                }
            }
            out.push(found?);
        }
        Some(out)
    };
    let out = derive();
    for parent in parents.values_mut() {
        parent.private_key.non_secure_erase();
    }
    out.ok_or(ImportError::HdCorrupt)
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
            .get(&pubkey_key(&pk.serialize()))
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
    use super::super::wallet_crypt::encrypt_cbc;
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
        let (file, fb) = parse_records(&recs, &P, "", |_| true).expect("unknown types are skipped");
        assert_eq!(file.keys.len(), 1);
        assert!(fb.is_none());
    }

    #[test]
    fn crypted_files_without_a_master_key_are_wrong_password() {
        // A `ckey` record with no `mkey` at all: Core's CheckCrypto cannot
        // unlock an empty mapMasterKeys (crypter.cpp:237-300) — the load
        // fails, and WrongPassword is the only honest typed answer (module
        // docs).
        let recs = vec![rec("ckey", &0u8.to_le_bytes(), b"\x00\x00\x00\x00")];
        assert_eq!(
            parse_records(&recs, &P, "", |_| true).unwrap_err(),
            ImportError::WrongPassword
        );

        // The same for a lone chdchain.
        let recs = vec![rec("chdchain", b"", b"\x01\x00\x00\x00")];
        assert_eq!(
            parse_records(&recs, &P, "", |_| true).unwrap_err(),
            ImportError::WrongPassword
        );

        // A well-shaped mkey whose derived key opens nothing: a wrong
        // password — bad padding and a non-matching key are the SAME one
        // error (card point 3).
        let s = scalar(0x21);
        let pk = pubkey_of(&s, true);
        let (key, iv) = derive_master_key(b"pw", &[7; 8], 2, &mut |_| true).expect("kdf");
        let mkey = mkey_rec(1, [7; 8], 0, 2, &encrypt_cbc(&key, &iv, &[0u8; 32]));
        let ckey = ckey_rec(&pk, &s, &key);
        let recs = vec![mkey, ckey];
        assert_eq!(
            parse_records(&recs, &P, "other", |_| true).unwrap_err(),
            ImportError::WrongPassword
        );
    }

    #[test]
    fn mixed_key_and_ckey_is_the_specific_error() {
        let s = scalar(0x21);
        let mut recs = vec![key_rec(&s, true, true)];
        recs.push(rec("ckey", &0u8.to_le_bytes(), b"\x00\x00\x00\x00"));
        assert_eq!(
            parse_records(&recs, &P, "", |_| true).unwrap_err(),
            ImportError::MixedKeyCkey
        );
    }

    #[test]
    fn wkey_is_refused() {
        let recs = vec![rec("wkey", b"00", b"0123456789abcdef")];
        assert_eq!(
            parse_records(&recs, &P, "", |_| true).unwrap_err(),
            ImportError::Wkey
        );
    }

    #[test]
    fn minversion_above_latest_is_too_new() {
        let recs = vec![rec("minversion", b"", &(99_999_999i32).to_le_bytes())];
        let e = parse_records(&recs, &P, "", |_| true).unwrap_err();
        assert_eq!(
            e,
            ImportError::TooNew {
                minversion: 99_999_999,
                latest: FEATURE_LATEST
            }
        );
        // Exactly FEATURE_LATEST is accepted.
        let ok = vec![rec("minversion", b"", &FEATURE_LATEST.to_le_bytes())];
        assert!(parse_records(&ok, &P, "", |_| true).is_ok());
        // Not 4 bytes → malformed.
        let bad = vec![rec("minversion", b"", &[1, 2])];
        assert_eq!(
            parse_records(&bad, &P, "", |_| true).unwrap_err(),
            ImportError::MalformedRecord {
                rtype: "minversion"
            }
        );
    }

    // ---- key records ------------------------------------------------------

    #[test]
    fn key_round_trip_compressed_with_hash() {
        let s = scalar(0x2a);
        let file = parse_records(&[key_rec(&s, true, true)], &P, "", |_| true)
            .expect("ok")
            .0;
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
        let file = parse_records(&[key_rec(&s, false, false)], &P, "", |_| true)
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
        let file = parse_records(&[key_rec(&s, true, true)], &P, "", |_| true)
            .expect("ok")
            .0;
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
            parse_records(&[rec("key", &pk_field(&pk), &v)], &P, "", |_| true).unwrap_err(),
            ImportError::KeyCorrupt
        );

        // Broken octet-string tag.
        let mut v = key_value(&s, true, false);
        v[7] = 0xff;
        assert_eq!(
            parse_records(&[rec("key", &pk_field(&pk), &v)], &P, "", |_| true).unwrap_err(),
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
            parse_records(&[rec("key", &pk_field(&pk), &v)], &P, "", |_| true).unwrap_err(),
            ImportError::KeyCorrupt
        );
    }

    #[test]
    fn key_pubkey_mismatch() {
        let s = scalar(0x2e);
        let other = scalar(0x2f);
        let v = key_value(&s, true, false);
        let e = parse_records(
            &[rec("key", &pk_field(&pubkey_of(&other, true)), &v)],
            &P,
            "",
            |_| true,
        )
        .unwrap_err();
        assert_eq!(e, ImportError::KeyPubkeyMismatch);
    }

    #[test]
    fn key_hash_mismatch() {
        let s = scalar(0x30);
        let mut v = key_value(&s, true, true);
        *v.last_mut().expect("hash present") ^= 0x01;
        let e = parse_records(
            &[rec("key", &pk_field(&pubkey_of(&s, true)), &v)],
            &P,
            "",
            |_| true,
        )
        .unwrap_err();
        assert_eq!(e, ImportError::KeyHashMismatch);
    }

    #[test]
    fn bad_pubkey_shape_is_corrupt() {
        let s = scalar(0x31);
        let v = key_value(&s, true, false);
        let e = parse_records(&[rec("key", &[0x05, 0x00], &v)], &P, "", |_| true).unwrap_err();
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
        let file = parse_records(&recs, &P, "", |_| true).expect("ok").0;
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
        let file = parse_records(&recs, &P, "", |_| true).expect("ok").0;
        assert_eq!(file.keys[0].time, 1_600_000_000);
        assert!(file.keys[0].hd_keypath.is_none());
    }

    #[test]
    fn broken_keymeta_means_no_metadata() {
        let s = scalar(0x34);
        let mut recs = vec![key_rec(&s, true, true)];
        recs.push(rec("keymeta", &pk_field(&pubkey_of(&s, true)), b"ab")); // truncated
        let file = parse_records(&recs, &P, "", |_| true).expect("ok").0;
        assert_eq!(file.keys[0].time, 1);
        assert!(file.keys[0].hd_keypath.is_none());
    }

    #[test]
    fn name_gives_label_and_marker() {
        let s = scalar(0x35);
        let addr = parse_records(&[key_rec(&s, true, true)], &P, "", |_| true)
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
        let file = parse_records(&recs, &P, "", |_| true).expect("ok").0;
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
        let addr = parse_records(&[key_rec(&s, true, true)], &P, "", |_| true)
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
        let file = parse_records(&recs, &P, "", |_| true).expect("ok").0;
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
        let file = parse_records(&recs, &P, "", |_| true).expect("ok").0;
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

    /// P6-X148 (P7-W3-f2-R M3): a script is filed under its own hash as in
    /// Core, and an unreadable one costs no key.
    #[test]
    fn x148_a_broken_cscript_costs_no_key() {
        let k = scalar(0x41);
        let script = vec![1u8, 2, 3];
        let mut v = vec![script.len() as u8];
        v.extend_from_slice(&script);
        let recs = [
            key_rec(&k, true, true),
            rec("cscript", &[9u8; 20], &v),
            rec("cscript", &[8u8; 20], &[200u8, 1, 2]),
            rec("cscript", &[7u8; 20], b""),
        ];
        let file = parse_records(&recs, &P, "", |_| true).expect("imports").0;
        assert_eq!(file.keys.len(), 1);
        assert_eq!(file.scripts.len(), 1);
        assert_eq!(
            file.scripts[0].address,
            Address::p2sh(Hash160::from_stored(hash160(&script)))
                .display(&P)
                .to_string()
        );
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
            parse_records(&[rec("hdchain", b"", &v)], &P, "", |_| true).unwrap_err(),
            ImportError::HdCorrupt
        );
        // id != Hash(seed).
        let mut v = hdchain_value(WORDS, "", &seed, &[(0, 5, 3)]);
        v[4] ^= 0x01;
        assert_eq!(
            parse_records(&[rec("hdchain", b"", &v)], &P, "", |_| true).unwrap_err(),
            ImportError::HdCorrupt
        );
        // fCrypted = 1.
        let mut v = hdchain_value(WORDS, "", &seed, &[(0, 5, 3)]);
        v[36] = 1;
        assert_eq!(
            parse_records(&[rec("hdchain", b"", &v)], &P, "", |_| true).unwrap_err(),
            ImportError::HdCorrupt
        );
        // Truncated seed.
        let mut v = hdchain_value(WORDS, "", &seed, &[(0, 5, 3)]);
        v.truncate(v.len() - 10);
        assert_eq!(
            parse_records(&[rec("hdchain", b"", &v)], &P, "", |_| true).unwrap_err(),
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
        ext.extend_from_slice(&0u32.to_be_bytes()); // child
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
        let (file, fb) = parse_records(&recs, &P, "", |_| true).expect("ok");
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
        let (file, fb) = parse_records(&recs, &P, "", |_| true).expect("ok");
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
        let (file, fb) = parse_records(&recs, &P, "", |_| true).expect("ok");
        assert_eq!(fb, Some(HdFallback::NoMatchingKey));
        assert!(file.hd.is_none());
        assert_eq!(file.keys.len(), 1, "the key itself is kept");
    }

    /// An `hdpubkey` record for `pubkey` at account / change / index.
    fn hdpub_rec(
        pubkey: &[u8],
        account: u32,
        change: u32,
        index: u32,
    ) -> (Vec<u8>, Zeroizing<Vec<u8>>) {
        let mut v = Vec::new();
        v.extend_from_slice(&1i32.to_le_bytes());
        v.push(74); // compact(74) + CExtPubKey
        v.push(5); // depth
        v.extend_from_slice(&[0u8; 4]); // fingerprint
        v.extend_from_slice(&index.to_be_bytes());
        v.extend_from_slice(&[7u8; 32]); // chainCode
        v.extend_from_slice(pubkey);
        v.extend_from_slice(&[3u8; 32]); // hdchainID
        v.extend_from_slice(&account.to_le_bytes());
        v.extend_from_slice(&change.to_le_bytes());
        rec("hdpubkey", &pk_field(pubkey), &v)
    }

    fn leaf(kc: &Keychain, account: u32, internal: bool, index: u32) -> Vec<u8> {
        kc.pubkey_at(account, internal, index)
            .expect("leaf")
            .serialize()
            .to_vec()
    }

    /// The 12-byte `keymeta` value of a key without an origin.
    fn meta_rec(pubkey: &[u8], time: i64) -> (Vec<u8>, Zeroizing<Vec<u8>>) {
        let mut v = 1i32.to_le_bytes().to_vec();
        v.extend_from_slice(&time.to_le_bytes());
        rec("keymeta", &pk_field(pubkey), &v)
    }

    fn name_rec(address: &str, label: &str) -> (Vec<u8>, Zeroizing<Vec<u8>>) {
        rec(
            "name",
            &pk_field(address.as_bytes()),
            &pk_field(label.as_bytes()),
        )
    }

    /// HD keys have no `key` record; their labels, times and paths count
    /// all the same, and the ones the words regenerate are not stored twice.
    #[test]
    fn hd_keys_keep_their_labels_and_the_birthday() {
        let seed = seed_of(WORDS, "");
        let kc = Keychain::from_seed(&seed, &P).expect("kc");
        let (a, b, c) = (
            leaf(&kc, 0, false, 0),
            leaf(&kc, 0, false, 1),
            leaf(&kc, 0, true, 0),
        );
        let addr_b = kc.address(0, false, 1, &P).expect("address");
        let t0 = 1_700_000_000i64;
        let mut recs = vec![
            rec(
                "hdchain",
                b"",
                &hdchain_value(WORDS, "", &seed, &[(0, 2, 1)]),
            ),
            hdpub_rec(&a, 0, 0, 0),
            hdpub_rec(&b, 0, 0, 1),
            hdpub_rec(&c, 0, 1, 0),
            meta_rec(&a, t0 + 500),
            meta_rec(&b, t0),
            meta_rec(&c, t0 + 900),
            name_rec(&addr_b, "Rent"),
        ];
        let (file, fb) = parse_records(&recs, &P, "", |_| true).expect("ok");
        assert_eq!(fb, None);
        assert_eq!(file.keys.len(), 3);
        assert_eq!(
            file.keys[2].hd_keypath.as_deref(),
            Some(format!("m/44'/{}'/0'/1/0", P.bip44_coin_type).as_str())
        );
        let times: Vec<i64> = file.keys.iter().map(|k| k.time).collect();
        assert_eq!(times, vec![t0 + 500, t0, t0 + 900]);
        let res = super::super::dumpwallet::import_file(&file, &P, &times).expect("import");
        assert!(res.hd.is_some());
        assert!(res.imported.is_empty(), "the words give these keys");
        assert_eq!(res.labels.len(), 1);
        assert_eq!(res.labels[0].address, addr_b);
        assert_eq!(res.labels[0].label, "Rent");
        assert_eq!(
            res.birthday,
            super::super::birthday::birthday_from_times(&[t0])
        );
        assert!(res.birthday.is_some());

        // One HD key without keymeta: the whole history, as in Core.
        recs.remove(4);
        let (file, _) = parse_records(&recs, &P, "", |_| true).expect("ok");
        assert_eq!(file.keys[0].time, 1);
    }

    /// No usable words (a wallet made with `-hdseed`): the HD keys have no
    /// other place than the seed, so every one is imported as its own key.
    #[test]
    fn hd_keys_without_words_are_all_imported() {
        let seed = seed_of(WORDS, "");
        let kc = Keychain::from_seed(&seed, &P).expect("kc");
        let recs = vec![
            rec("hdchain", b"", &hdchain_value("", "", &seed, &[(0, 2, 1)])),
            hdpub_rec(&leaf(&kc, 0, false, 0), 0, 0, 0),
            hdpub_rec(&leaf(&kc, 0, false, 1), 0, 0, 1),
            hdpub_rec(&leaf(&kc, 0, true, 0), 0, 1, 0),
        ];
        let (file, fb) = parse_records(&recs, &P, "", |_| true).expect("ok");
        assert_eq!(fb, Some(HdFallback::NoMnemonic));
        assert!(file.hd.is_none());
        let res = super::super::dumpwallet::import_file(&file, &P, &[]).expect("import");
        let got: BTreeSet<String> = res
            .imported
            .addresses(&P)
            .expect("addresses")
            .into_iter()
            .collect();
        let want: BTreeSet<String> = [(false, 0), (false, 1), (true, 0)]
            .into_iter()
            .map(|(i, n)| kc.address(0, i, n, &P).expect("address"))
            .collect();
        assert_eq!(got, want);
    }

    /// Keys of another account are not on the paths the words restore
    /// here: they are kept as keys of their own. A key that also has a
    /// `key` record counts once.
    #[test]
    fn hd_keys_outside_the_first_account_are_imported() {
        let seed = seed_of(WORDS, "");
        let kc = Keychain::from_seed(&seed, &P).expect("kc");
        let other = kc.derive_key(1, false, 4).expect("leaf");
        let scalar = other.private_key.secret_bytes();
        let recs = vec![
            rec(
                "hdchain",
                b"",
                &hdchain_value(WORDS, "", &seed, &[(0, 1, 0), (1, 5, 0)]),
            ),
            hdpub_rec(&leaf(&kc, 0, false, 0), 0, 0, 0),
            hdpub_rec(&leaf(&kc, 1, false, 3), 1, 0, 3),
            hdpub_rec(&leaf(&kc, 1, false, 4), 1, 0, 4),
            rec(
                "key",
                &pk_field(&leaf(&kc, 1, false, 4)),
                &key_value(&scalar, true, true),
            ),
        ];
        let (file, fb) = parse_records(&recs, &P, "", |_| true).expect("ok");
        assert_eq!(fb, None);
        assert_eq!(file.keys.len(), 3);
        let res = super::super::dumpwallet::import_file(&file, &P, &[]).expect("import");
        let got: BTreeSet<String> = res
            .imported
            .addresses(&P)
            .expect("addresses")
            .into_iter()
            .collect();
        let want: BTreeSet<String> = [3, 4]
            .into_iter()
            .map(|n| kc.address(1, false, n, &P).expect("address"))
            .collect();
        assert_eq!(got, want);
    }

    /// P6-X148: an HD key under another coin type Core has used (10226 in a
    /// 2021 build, `-extcoinindex`) is kept as a key of its own, beside the
    /// ones the words give; a wallet of such keys only is imported singly.
    #[test]
    fn x148_hd_keys_of_another_coin_type_are_imported() {
        let seed = seed_of(WORDS, "");
        let kc = Keychain::from_seed(&seed, &P).expect("kc");
        let chain = || {
            rec(
                "hdchain",
                b"",
                &hdchain_value(WORDS, "", &seed, &[(0, 9, 0)]),
            )
        };
        for coin in COIN_TYPES.into_iter().filter(|&c| c != P.bip44_coin_type) {
            let old = Params {
                bip44_coin_type: coin,
                ..P
            };
            let kc_old = Keychain::from_seed(&seed, &old).expect("kc");
            let old_recs = || {
                [
                    hdpub_rec(&leaf(&kc_old, 0, false, 3), 0, 0, 3),
                    hdpub_rec(&leaf(&kc_old, 0, true, 4), 0, 1, 4),
                ]
            };
            let want: BTreeSet<String> = [(false, 3), (true, 4)]
                .into_iter()
                .map(|(i, n)| kc_old.address(0, i, n, &P).expect("address"))
                .collect();
            // Mixed: the words give the one key, the others are kept too.
            let mut recs = vec![chain(), hdpub_rec(&leaf(&kc, 0, false, 5), 0, 0, 5)];
            recs.extend(old_recs());
            let (file, fb) = parse_records(&recs, &P, "", |_| true).expect("mixed");
            assert_eq!(fb, None, "coin {coin}");
            assert!(file.hd.is_some());
            assert_eq!(
                file.keys[1].hd_keypath.as_deref(),
                Some(format!("m/44'/{coin}'/0'/0/3").as_str())
            );
            let res = super::super::dumpwallet::import_file(&file, &P, &[]).expect("import");
            let got: BTreeSet<String> = res
                .imported
                .addresses(&P)
                .expect("addresses")
                .into_iter()
                .collect();
            assert_eq!(got, want, "coin {coin}");
            // Only such keys: no words, every key kept.
            let mut recs = vec![chain()];
            recs.extend(old_recs());
            let (file, fb) = parse_records(&recs, &P, "", |_| true).expect("old only");
            assert_eq!(fb, Some(HdFallback::NoMatchingKey), "coin {coin}");
            let res = super::super::dumpwallet::import_file(&file, &P, &[]).expect("import");
            assert_eq!(res.imported.len(), 2);
        }
    }

    /// An HD key the seed does not give, a hardened index, or HD keys with
    /// no chain at all: refused, never a partial import.
    #[test]
    fn hd_keys_the_seed_does_not_give_are_refused() {
        let seed = seed_of(WORDS, "");
        let kc = Keychain::from_seed(&seed, &P).expect("kc");
        let chain = || {
            rec(
                "hdchain",
                b"",
                &hdchain_value(WORDS, "", &seed, &[(0, 2, 0)]),
            )
        };
        let first = || hdpub_rec(&leaf(&kc, 0, false, 0), 0, 0, 0);
        for (what, recs) in [
            (
                "another key",
                vec![
                    chain(),
                    first(),
                    hdpub_rec(&pubkey_of(&[9u8; 32], true), 0, 0, 1),
                ],
            ),
            (
                "another account",
                vec![
                    chain(),
                    first(),
                    hdpub_rec(&leaf(&kc, 0, false, 1), 2, 0, 1),
                ],
            ),
            (
                "hardened index",
                vec![
                    chain(),
                    first(),
                    hdpub_rec(&leaf(&kc, 0, false, 1), 0, 0, 0x8000_0001),
                ],
            ),
            (
                "hardened account",
                vec![
                    chain(),
                    first(),
                    hdpub_rec(&leaf(&kc, 0, false, 1), 0x8000_0000, 0, 1),
                ],
            ),
            ("no chain", vec![first()]),
        ] {
            assert_eq!(
                parse_records(&recs, &P, "", |_| true).unwrap_err(),
                ImportError::HdCorrupt,
                "{what}"
            );
        }
    }

    #[test]
    fn hd_no_words_falls_back_singly() {
        let seed = seed_of(WORDS, "");
        let v = hdchain_value("", "", &seed, &[(0, 1, 1)]);
        let (file, fb) = parse_records(&[rec("hdchain", b"", &v)], &P, "", |_| true).expect("ok");
        assert_eq!(fb, Some(HdFallback::NoMnemonic));
        assert!(file.hd.is_none());
    }

    // ---- defaultkey / flags / bestblock --------------------------------------

    #[test]
    fn defaultkey_shape_is_checked() {
        // The value is a size-prefixed CPubKey (pubkey.h:128-134).
        let mut ok = vec![0x21u8, 0x02];
        ok.extend_from_slice(&[1u8; 32]);
        assert!(parse_records(&[rec("defaultkey", b"", &ok)], &P, "", |_| true).is_ok());
        let bad = vec![0x05u8, 0x00, 0x00];
        assert_eq!(
            parse_records(&[rec("defaultkey", b"", &bad)], &P, "", |_| true).unwrap_err(),
            ImportError::MalformedRecord {
                rtype: "defaultkey"
            }
        );
    }

    #[test]
    fn flags_needs_eight_bytes() {
        assert!(parse_records(&[rec("flags", b"", &0u64.to_le_bytes())], &P, "", |_| true).is_ok());
        assert_eq!(
            parse_records(&[rec("flags", b"", &[1, 2])], &P, "", |_| true).unwrap_err(),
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
        let file = parse_records(&[rec("bestblock", b"", &v)], &P, "", |_| true)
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
        let file = parse_records(&[rec("bestblock", b"", &v)], &P, "", |_| true)
            .expect("ok")
            .0;
        assert!(file.header.best_block_hash.is_none());
    }

    // ---- birthday -------------------------------------------------------------

    fn birthday_of(recs: &[(Vec<u8>, Zeroizing<Vec<u8>>)]) -> Option<i64> {
        let (file, _) = parse_records(recs, &P, "", |_| true).expect("ok");
        let times: Vec<i64> = file.keys.iter().map(|k| k.time).collect();
        super::super::birthday::birthday_from_times(&times)
    }

    /// Core's rule (UpdateTimeFirstKey, wallet.cpp:649-658): the earliest
    /// time, and the whole history as soon as ONE key's time is unknown: 1
    /// (an imported private key), 0, or no `keymeta` at all.
    #[test]
    fn one_unknown_time_means_the_whole_history() {
        let (s1, s2, s3) = (scalar(0x40), scalar(0x41), scalar(0x42));
        let key = |s: &[u8; 32]| {
            rec(
                "key",
                &pk_field(&pubkey_of(s, true)),
                &key_value(s, true, true),
            )
        };
        let meta = |s: &[u8; 32], t: i64| meta_rec(&pubkey_of(s, true), t);
        let mut recs = vec![
            key(&s1),
            meta(&s1, 1_650_000_000),
            key(&s2),
            meta(&s2, 1_600_000_000),
        ];
        assert_eq!(birthday_of(&recs), Some(1_600_000_000 - 86_400));
        recs.push(key(&s3));
        assert_eq!(birthday_of(&recs), Some(0), "no keymeta");
        for unknown in [1, 0, -5] {
            recs.push(meta(&s3, unknown));
            assert_eq!(birthday_of(&recs), Some(0), "time {unknown}");
            recs.pop();
        }
        recs.push(meta(&s3, 1_500_000_000));
        assert_eq!(birthday_of(&recs), Some(1_500_000_000 - 86_400));
        // No key at all: no birthday of its own.
        assert_eq!(birthday_of(&[]), None);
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
        let file = parse_wallet_dat(&bytes, &P, "", |_| true).expect("fixture parses");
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
        let bdb = read_main(&bytes, |_| false).expect("fixture is a valid bdb");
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
        let res = import_wallet_dat(&bytes, &P, "", |_| true).expect("fixture imports");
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

    // ---- the encrypted fixture (P7-W1c) -----------------------------------

    fn fixture_encrypted_bytes() -> Vec<u8> {
        std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/wallet-regtest-encrypted.dat"
        ))
        .expect("fixture reads")
    }

    /// The throwaway password the fixture was made with — lives ONLY in
    /// this test. Reproduce with
    /// `bash tools/regtest/make-encrypted-wallet.sh <this password>`
    /// (the script takes it as its single argument and never stores it).
    const FIXTURE_PW: &str = "w1c-regtest-throwaway-2026";

    /// An `mkey` record: key = `"mkey"` + nID u32-le; value =
    /// `<compact><crypted 32-byte master><8 salt><method u32-le><iters
    /// u32-le><0>` (the empty vchOtherDerivationParameters).
    fn mkey_rec(
        id: u32,
        salt: [u8; 8],
        method: u32,
        iters: u32,
        crypted: &[u8],
    ) -> (Vec<u8>, Zeroizing<Vec<u8>>) {
        let mut k = vec![4, b'm', b'k', b'e', b'y'];
        k.extend_from_slice(&id.to_le_bytes());
        let mut v = vec![crypted.len() as u8];
        v.extend_from_slice(crypted);
        v.push(8);
        v.extend_from_slice(&salt);
        v.extend_from_slice(&method.to_le_bytes());
        v.extend_from_slice(&iters.to_le_bytes());
        v.push(0);
        (k, Zeroizing::new(v))
    }

    /// Some `ckey`, so that the file counts as encrypted.
    fn any_ckey() -> (Vec<u8>, Zeroizing<Vec<u8>>) {
        let s = scalar(0x7c);
        ckey_rec(&pubkey_of(&s, true), &s, &[1u8; 32])
    }

    /// A `ckey` record: value = `<compact><AES-256-CBC(pt=scalar,
    /// IV=[`ckey_iv`])>`; the pubkey rides in the record key.
    fn ckey_rec(pk: &[u8], scalar: &[u8; 32], key: &[u8; 32]) -> (Vec<u8>, Zeroizing<Vec<u8>>) {
        let iv = ckey_iv(pk);
        let ct = encrypt_cbc(key, &iv, scalar);
        let mut v = vec![ct.len() as u8];
        v.extend_from_slice(&ct);
        rec("ckey", &pk_field(pk), &v)
    }

    /// A crypted `chdchain` (fCrypted = 1): id = sha256d(seed); seed,
    /// words and passphrase each crypted under IV = id[..16] (empty
    /// words/passphrase stored as an empty blob, as Core does).
    fn chdchain_crypted_rec(
        seed: &[u8],
        words: &str,
        passphrase: &str,
        accounts: &[(u32, u32, u32)],
        key: &[u8; 32],
    ) -> (Vec<u8>, Zeroizing<Vec<u8>>) {
        let id = sha256d(seed);
        let mut iv = [0u8; 16];
        iv.copy_from_slice(&id[..16]);
        let cseed = encrypt_cbc(key, &iv, seed);
        let cwords = if words.is_empty() {
            Vec::new()
        } else {
            encrypt_cbc(key, &iv, words.as_bytes())
        };
        let cpass = if passphrase.is_empty() {
            Vec::new()
        } else {
            encrypt_cbc(key, &iv, passphrase.as_bytes())
        };
        let mut p = Vec::new();
        p.push(cseed.len() as u8);
        p.extend_from_slice(&cseed);
        p.push(cwords.len() as u8);
        p.extend_from_slice(&cwords);
        p.push(cpass.len() as u8);
        p.extend_from_slice(&cpass);
        p.push(accounts.len() as u8);
        for (a, e, i) in accounts {
            p.extend_from_slice(&a.to_le_bytes());
            p.extend_from_slice(&e.to_le_bytes());
            p.extend_from_slice(&i.to_le_bytes());
        }
        let mut v = vec![1u8, 0, 0, 0];
        v.extend_from_slice(&id);
        v.push(1);
        v.extend_from_slice(&p);
        rec("chdchain", b"", &v)
    }

    #[test]
    fn fixture_encrypted_wallet_imports() {
        let bytes = fixture_encrypted_bytes();
        let file = parse_wallet_dat(&bytes, &P, FIXTURE_PW, |_| true).expect("fixture parses");
        assert!(!file.keys.is_empty(), "the fixture has keys");
        // Every key's address derives from the key itself — the same
        // self-consistency check the plain fixture gets.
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
        // The full import agrees with the parse.
        let res = import_wallet_dat(&bytes, &P, FIXTURE_PW, |_| true).expect("fixture imports");
        let nonempty = file
            .keys
            .iter()
            .filter(|k| k.label.as_deref().is_some_and(|l| !l.is_empty()))
            .count();
        assert_eq!(res.labels.len(), nonempty);
        assert_eq!(res.hd.is_some(), file.hd.is_some());
    }

    #[test]
    fn fixture_wrong_passwords_are_one_error() {
        let bytes = fixture_encrypted_bytes();
        // The wrong password: the master-key walk opens nothing.
        assert_eq!(
            parse_wallet_dat(&bytes, &P, "definitely-not-the-password", |_| true).unwrap_err(),
            ImportError::WrongPassword
        );
        // The empty password is just another wrong password (Core feeds
        // its raw bytes straight into the SHA loop; a fixture made with a
        // non-empty password cannot open with an empty one).
        assert_eq!(
            parse_wallet_dat(&bytes, &P, "", |_| true).unwrap_err(),
            ImportError::WrongPassword
        );
    }

    #[test]
    fn wallet_dat_is_encrypted_judges_both_fixtures_and_the_garbage() {
        // Plain fixture: no crypted material — the password is never
        // consulted for it (module docs).
        assert!(!wallet_dat_is_encrypted(&fixture_bytes()).expect("plain reads"));
        // Encrypted fixture: `mkey` + `ckey` + `chdchain` — the same
        // three types the importer's `encrypted` classification counts.
        assert!(wallet_dat_is_encrypted(&fixture_encrypted_bytes()).expect("crypted reads"));
        // A file that is not a Berkeley DB environment: the typed bdb
        // error — the same one the import would return, so the restore
        // arm never reads a second time to learn it. (Sized past the
        // minimum so the magic check, not the length check, refuses.)
        assert_eq!(
            wallet_dat_is_encrypted(&vec![0u8; 8192]).unwrap_err(),
            ImportError::BdbFile {
                detail: "not a Berkeley DB 4.8 btree environment (magic, version, encryption or meta type)"
                    .to_string()
            }
        );
        // A truncated file (card P7-W2 test list): the reader's bounds
        // check fails before any record is read.
        let plain = fixture_bytes();
        assert_eq!(
            wallet_dat_is_encrypted(&plain[..plain.len() - 7]).unwrap_err(),
            ImportError::BdbFile {
                detail: "truncated file, or a page or item runs past the end".to_string()
            }
        );
    }

    #[test]
    fn truncated_fixture_is_a_typed_error_not_a_panic() {
        // The import path on a truncated file: the same typed bdb error
        // the pre-check gets — the reader refuses it before the record
        // pass (no partial parse, no panic).
        let plain = fixture_bytes();
        assert_eq!(
            import_wallet_dat(&plain[..plain.len() - 7], &P, "", |_| true).unwrap_err(),
            ImportError::BdbFile {
                detail: "truncated file, or a page or item runs past the end".to_string()
            }
        );
    }

    #[test]
    fn non_ascii_password_is_used_byte_for_byte() {
        // Core feeds the passphrase's RAW BYTES into the SHA loop — no
        // normalisation of any kind. The KDF does the same: the UTF-8
        // bytes of this password derive a key that opens a record
        // encrypted under exactly those bytes…
        let pw = "pässwörd €";
        let s = scalar(0x7a);
        let pk = pubkey_of(&s, true);
        let salt = [9u8; 8];
        let (key, iv) = derive_master_key(pw.as_bytes(), &salt, 2, &mut |_| true).expect("kdf");
        let recs = vec![
            mkey_rec(1, salt, 0, 2, &encrypt_cbc(&key, &iv, &key[..])),
            ckey_rec(&pk, &s, &key),
        ];
        let file = parse_records(&recs, &P, pw, |_| true).expect("opens");
        assert_eq!(file.0.keys.len(), 1);
        // …and a differently-spelled password (different bytes) must not
        // open it.
        assert_eq!(
            parse_records(&recs, &P, "passwörd €", |_| true).unwrap_err(),
            ImportError::WrongPassword
        );
    }

    #[test]
    fn ascending_mkey_walk_selects_the_one_that_opens() {
        // Two mkey records (the old password's FIRST, as a change in
        // passphrase can leave during the write): the walk is by
        // ascending nID; the first master that decrypts AND opens the
        // first ckey counts — here the second.
        let s = scalar(0x7b);
        let pk = pubkey_of(&s, true);
        let salt_a = [1u8; 8];
        let salt_b = [2u8; 8];
        let (ka, iva) = derive_master_key(b"old-password", &salt_a, 2, &mut |_| true).expect("kdf");
        let (kb, ivb) = derive_master_key(b"new-password", &salt_b, 2, &mut |_| true).expect("kdf");
        let recs = vec![
            mkey_rec(1, salt_a, 0, 2, &encrypt_cbc(&ka, &iva, &[0u8; 32])),
            mkey_rec(2, salt_b, 0, 2, &encrypt_cbc(&kb, &ivb, &kb[..])),
            ckey_rec(&pk, &s, &kb),
        ];
        let file = parse_records(&recs, &P, "new-password", |_| true).expect("second mkey opens");
        assert_eq!(file.0.keys.len(), 1);
        // The old password: its blob decrypts, but it cannot open the
        // ckey — the one error, not a partial import.
        assert_eq!(
            parse_records(&recs, &P, "old-password", |_| true).unwrap_err(),
            ImportError::WrongPassword
        );
    }

    #[test]
    fn duplicate_mkey_id_is_damaged() {
        // Core aborts on a duplicate nID (walletdb.cpp:406-409).
        let salt = [3u8; 8];
        let (k, iv) = derive_master_key(b"pw", &salt, 2, &mut |_| true).expect("kdf");
        let blob = encrypt_cbc(&k, &iv, &[0u8; 32]);
        let recs = vec![
            mkey_rec(7, salt, 0, 2, &blob),
            mkey_rec(7, salt, 0, 2, &blob),
            any_ckey(),
        ];
        assert_eq!(
            parse_records(&recs, &P, "pw", |_| true).unwrap_err(),
            ImportError::DuplicateMkey { id: 7 }
        );
    }

    #[test]
    fn derivation_method_one_is_refused() {
        let recs = vec![mkey_rec(1, [4u8; 8], 1, 2, &[0u8; 48]), any_ckey()];
        assert_eq!(
            parse_records(&recs, &P, "pw", |_| true).unwrap_err(),
            ImportError::UnsupportedMethod { method: 1 }
        );
    }

    #[test]
    fn kdf_iteration_bounds_are_refused_at_once() {
        // 0: refused BEFORE any SHA runs (Core's SetKeyFromPassphrase
        // fails on nRounds < 1, crypter.cpp:40-42). Above the cap: a
        // crafted file must not hang the app.
        for iterations in [0, MAX_KDF_ROUNDS + 1, 4_000_000_000] {
            let recs = [mkey_rec(1, [5u8; 8], 0, iterations, &[0u8; 48]), any_ckey()];
            assert_eq!(
                parse_records(&recs, &P, "pw", |_| panic!("no SHA round")).unwrap_err(),
                ImportError::BadKdfIterations { iterations }
            );
        }
        // P6-X148: all records together stay under the same cap ...
        let recs = [
            mkey_rec(1, [5u8; 8], 0, MAX_KDF_ROUNDS, &[0u8; 48]),
            mkey_rec(2, [5u8; 8], 0, 1, &[0u8; 48]),
            any_ckey(),
        ];
        assert_eq!(
            parse_records(&recs, &P, "pw", |_| panic!("no SHA round")).unwrap_err(),
            ImportError::BadKdfIterations {
                iterations: MAX_KDF_ROUNDS + 1
            }
        );
        // ... and there are at most 16.
        let mut recs: Vec<_> = (0..17)
            .map(|id| mkey_rec(id, [5u8; 8], 0, 1, &[0u8; 48]))
            .collect();
        recs.push(any_ckey());
        assert_eq!(
            parse_records(&recs, &P, "pw", |_| panic!("no SHA round")).unwrap_err(),
            ImportError::MalformedRecord { rtype: "mkey" }
        );
    }

    /// P6-X148 (closing review F1): an `mkey` alone encrypts nothing. Core
    /// leaves one beside plain `key` records (a wallet made with a password,
    /// restarted before it had a key); those keys count.
    #[test]
    fn x148_an_mkey_beside_plain_keys_is_an_open_file() {
        let s = scalar(0x31);
        let salt = [9u8; 8];
        let recs = vec![mkey_rec(1, salt, 0, 2, &[0u8; 48]), key_rec(&s, true, true)];
        let (file, _) = parse_records(&recs, &P, "", |_| panic!("no SHA round")).expect("parses");
        assert_eq!(file.keys.len(), 1);
        // A crypted chain beside a plain key is a torn encrypt, as a ckey is.
        let recs = vec![
            chdchain_crypted_rec(&[0x11u8; 32], "", "", &[(0, 1, 0)], &[7u8; 32]),
            key_rec(&s, true, true),
            mkey_rec(1, salt, 0, 2, &[0u8; 48]),
        ];
        assert_eq!(
            parse_records(&recs, &P, "pw", |_| true).unwrap_err(),
            ImportError::MixedKeyCkey
        );
    }

    /// P6-X148 (closing review F2): without a `ckey` the HD chain decides
    /// which master key counts.
    #[test]
    fn x148_without_a_ckey_the_chdchain_chooses_the_master() {
        let salt = [10u8; 8];
        let (k, iv) = derive_master_key(b"pw", &salt, 2, &mut |_| true).expect("kdf");
        let master = [0x5au8; 32];
        let recs = vec![
            // Its blob decrypts under the same password, to another master.
            mkey_rec(1, salt, 0, 2, &encrypt_cbc(&k, &iv, &[0x0eu8; 32])),
            mkey_rec(2, salt, 0, 2, &encrypt_cbc(&k, &iv, &master)),
            chdchain_crypted_rec(&[0x22u8; 32], "", "", &[(0, 1, 0)], &master),
        ];
        let (_, fb) = parse_records(&recs, &P, "pw", |_| true).expect("the second one opens it");
        assert_eq!(fb, Some(HdFallback::NoMnemonic));
        assert_eq!(
            parse_records(&recs[..1], &P, "pw", |_| true)
                .map(|(d, _)| d.keys.len())
                .ok(),
            Some(0),
            "and an mkey alone is nothing"
        );
    }

    /// P6-X148 (closing review F3): a file without any private key is not a
    /// wallet to restore; before, it became an empty one.
    #[test]
    fn x148_a_file_without_private_keys_is_refused() {
        let bytes = super::super::bdb::tests::basic_file(4096, false);
        assert_eq!(
            import_wallet_dat(&bytes, &P, "", |_| true).map(|r| r.imported.len()),
            Err(ImportError::NoPrivateKeys)
        );
    }

    /// P6-X148 (closing review F4, F5): the HD counters and the account have
    /// the same ceiling as in a dump; past it the wallet could not open again.
    #[test]
    fn x148_hd_counters_and_accounts_are_bounded() {
        let key = [0x44u8; 32];
        let seed = [0x33u8; 64];
        let max = MAX_DERIVATION_INDEX;
        for accounts in [[(0, max, max)], [(MAX_ACCOUNT, 1, 1)]] {
            let (_, v) = chdchain_crypted_rec(&seed, "", "", &accounts, &key);
            assert!(parse_hdchain_value(&v, Some(&key)).is_ok(), "{accounts:?}");
            let plain = hdchain_value("", "", &seed, &accounts);
            assert!(parse_hdchain_value(&plain, None).is_ok(), "{accounts:?}");
        }
        for accounts in [
            [(0, max + 1, 0)],
            [(0, 0, max + 1)],
            [(MAX_ACCOUNT + 1, 1, 1)],
            [(u32::MAX, 1, 1)],
        ] {
            let (_, v) = chdchain_crypted_rec(&seed, "", "", &accounts, &key);
            assert!(
                matches!(
                    parse_hdchain_value(&v, Some(&key)),
                    Err(ImportError::HdCorrupt)
                ),
                "{accounts:?}"
            );
            let plain = hdchain_value("", "", &seed, &accounts);
            assert!(
                matches!(
                    parse_hdchain_value(&plain, None),
                    Err(ImportError::HdCorrupt)
                ),
                "{accounts:?}"
            );
        }
    }

    #[test]
    fn kdf_progress_can_cancel() {
        // Two mkeys, same salt and rounds. mkey#1's blob is crypted under
        // a WRONG key, so it decrypts to garbage and the walk moves on —
        // its KDF reports 100,000 / 200,000 / 250,000 (recorded in
        // `seen`). mkey#2's blob is valid, but the callback cancels its
        // KDF at the first report (when `seen` is no longer empty).
        let salt = [6u8; 8];
        let (k, iv) = derive_master_key(b"pw", &salt, 250_000, &mut |_| true).expect("kdf");
        let wrong = [0xffu8; 32];
        let bad_blob = encrypt_cbc(&wrong, &iv, &[0u8; 32]);
        let good_blob = encrypt_cbc(&k, &iv, &[0u8; 32]);
        let recs = vec![
            mkey_rec(1, salt, 0, 250_000, &bad_blob),
            mkey_rec(2, salt, 0, 250_000, &good_blob),
            any_ckey(),
        ];
        let mut seen: Vec<u32> = Vec::new();
        let err = parse_records(&recs, &P, "pw", |n| {
            // The first KDF run reports three times (100k, 200k, 250k);
            // cancel once that run is over — i.e. from the second run on.
            if seen.len() >= 3 {
                return false;
            }
            seen.push(n);
            true
        })
        .unwrap_err();
        assert_eq!(err, ImportError::Cancelled);
        // The first mkey's KDF reported every 100,000 rounds and at the end.
        assert_eq!(seen, vec![100_000, 200_000, 250_000]);
    }

    #[test]
    fn flipped_bytes_in_the_fixture_are_typed_errors() {
        let bytes = fixture_encrypted_bytes();
        let recs0 = read_main(&bytes, |_| false)
            .expect("fixture is a valid bdb")
            .records;
        let is_ty = |k: &[u8], t: &str| -> bool {
            let Some(n) = k.first().map(|b| *b as usize) else {
                return false;
            };
            let Some(s) = k.get(1..1 + n) else {
                return false;
            };
            std::str::from_utf8(s).is_ok_and(|s| s == t)
        };
        // (a) a byte of the crypted master key: the blob no longer
        // decrypts — the walk simply finds nothing that opens.
        let mut recs = recs0.clone();
        for r in recs.iter_mut() {
            if is_ty(&r.0, "mkey") {
                r.1[1] ^= 0xff; // inside the crypted blob
                break;
            }
        }
        assert_eq!(
            parse_records(&recs, &P, FIXTURE_PW, |_| true).unwrap_err(),
            ImportError::WrongPassword
        );
        // (b) a byte deep in a ckey ciphertext: the key is corrupt —
        // NEVER a partial import (card point 4).
        let mut recs = recs0.clone();
        for r in recs.iter_mut() {
            if is_ty(&r.0, "ckey") {
                r.1[20] ^= 0xff;
                break;
            }
        }
        match parse_records(&recs, &P, FIXTURE_PW, |_| true).unwrap_err() {
            // The crypted scalar no longer decrypts (garbage padding), so
            // the master never opens the first ckey: Core's Unlock reports
            // "Invalid master key" — the one error, never a partial import.
            ImportError::WrongPassword => {}
            other => panic!("expected wrong password, got {other}"),
        }
        // (c) a byte of the public key itself: the IV (the first 16 bytes
        // of the pubkey's sha256d) changes with it, so the crypted scalar
        // no longer decrypts — the master never opens a ckey. Core's
        // Unlock reports exactly that as "Invalid master key"
        // (crypter.cpp:237-300): the one error is WrongPassword, not a
        // partial import.
        let mut recs = recs0.clone();
        for r in recs.iter_mut() {
            if is_ty(&r.0, "ckey") {
                r.0[6] ^= 0xff; // the pubkey's prefix byte
                break;
            }
        }
        assert_eq!(
            parse_records(&recs, &P, FIXTURE_PW, |_| true).unwrap_err(),
            ImportError::WrongPassword
        );
    }

    #[test]
    fn chdchain_corruption_is_hd_corrupt() {
        // The master opens the ckey, the chain beside it is damaged.
        let salt = [0x2au8; 8];
        let (k, iv) = derive_master_key(b"pw", &salt, 2, &mut |_| true).expect("kdf");
        let key: [u8; 32] = *k;
        let s = scalar(0x2a);
        let mk = mkey_rec(1, salt, 0, 2, &encrypt_cbc(&k, &iv, &key));
        let ck = ckey_rec(&pubkey_of(&s, true), &s, &key);
        let seed = [0x11u8; 32];
        // (a) a byte of the chain id: the decrypted seed's double
        // SHA-256 no longer equals the id (crypter.cpp:471).
        // (b) a byte of the crypted seed: bad padding or a bad length —
        // either way HdCorrupt, never a partial import.
        for at in [4, 40] {
            let (k, mut v) =
                chdchain_crypted_rec(&seed, "one two three four", "pass", &[(0, 1, 0)], &key);
            v[at] ^= 1;
            let hd = (k, v);
            assert_eq!(
                parse_records(&[ck.clone(), hd.clone(), mk.clone()], &P, "pw", |_| true)
                    .unwrap_err(),
                ImportError::HdCorrupt
            );
            // Without a ckey nothing opens, as Core's Unlock just fails.
            assert_eq!(
                parse_records(&[hd, mk.clone()], &P, "pw", |_| true).unwrap_err(),
                ImportError::WrongPassword
            );
        }
    }

    #[test]
    fn chdchain_without_words_falls_back_to_single_keys() {
        // An EMPTY words field is allowed (card point 5); the wallet then
        // says its keys were imported singly (same rule as a plain
        // hdchain without a mnemonic). No ckey in the list: the chain
        // itself selects the master.
        let salt = [0x2bu8; 8];
        let (k, iv) = derive_master_key(b"pw", &salt, 2, &mut |_| true).expect("kdf");
        let key: [u8; 32] = *k;
        let seed = [0x33u8; 32];
        let recs = vec![
            mkey_rec(1, salt, 0, 2, &encrypt_cbc(&k, &iv, &key)),
            chdchain_crypted_rec(&seed, "", "", &[(0, 1, 0)], &key),
        ];
        let (_file, fb) = parse_records(&recs, &P, "pw", |_| true).expect("parses");
        assert_eq!(fb, Some(HdFallback::NoMnemonic));
    }

    #[test]
    fn encrypted_debug_and_errors_carry_no_secrets() {
        let s = scalar(0x52);
        let pk = pubkey_of(&s, true);
        let salt = [8u8; 8];
        let (k, iv) = derive_master_key(b"secretpw", &salt, 2, &mut |_| true).expect("kdf");
        let wif = wif_encode(&s, true, &P);
        let hex = hex_of(&s);
        let recs = vec![
            mkey_rec(1, salt, 0, 2, &encrypt_cbc(&k, &iv, &k[..])),
            ckey_rec(&pk, &s, &k),
        ];
        let (file, _) = parse_records(&recs, &P, "secretpw", |_| true).expect("ok");
        let dbg = format!("{file:?}");
        assert!(!dbg.contains(&wif), "wif in DumpKey Debug");
        assert!(!dbg.contains(&hex), "hex in DumpFile Debug");
        // The wrong-password error names no content either.
        let et = format!(
            "{}",
            parse_records(&recs, &P, "nope", |_| true).unwrap_err()
        );
        assert!(!et.contains(&wif));
        assert!(!et.contains(&hex));
        assert!(!et.contains("secretpw"));
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 2000,
            max_shrink_iters: 50,
            ..ProptestConfig::default()
        })]
        fn random_encrypted_record_mutations_never_panic(seed in any::<[u8; 32]>(), flip in 0usize..64) {
        // The card's 2,000 random mutations: build a well-shaped encrypted
        // record list, flip one byte at a bounded offset, and require a
        // typed Result — never a panic.
        let mut sc = seed;
        sc[31] |= 1; // a non-zero scalar (pubkey_of rejects the all-zero key)
        let pk = pubkey_of(&sc, true);
        let salt = [
            seed[0], seed[1], seed[2], seed[3],
            seed[4], seed[5], seed[6], seed[7],
        ];
        let (k, iv) = derive_master_key(b"pw", &salt, 1, &mut |_| true).expect("kdf");
        let mut recs = vec![
            mkey_rec(1, salt, 0, 1, &encrypt_cbc(&k, &iv, &k[..])),
            ckey_rec(&pk, &sc, &k),
        ];
        let idx = flip % recs.len();
        let off = flip % recs[idx].1.len().max(1);
        if recs[idx].1.get(off).is_some() {
            recs[idx].1[off] ^= 0xff;
        }
        let _ = parse_records(&recs, &P, "pw", |_| true); // Ok or Err, never a panic
        }
    }

    // ---- secrets never leak ---------------------------------------------------

    #[test]
    fn debug_and_errors_carry_no_secrets() {
        let s = scalar(0x50);
        let wif = wif_encode(&s, true, &P);
        let hex = hex_of(&s);
        // Filled Debug output.
        let (file, _) = parse_records(&[key_rec(&s, true, true)], &P, "", |_| true).expect("ok");
        let dbg = format!("{file:?}");
        assert!(!dbg.contains(&wif), "wif in DumpKey Debug");
        assert!(!dbg.contains(&hex), "hex in DumpFile Debug");
        // Error texts never carry content either.
        let other = scalar(0x51);
        let v = key_value(&s, true, false);
        let e = parse_records(
            &[rec("key", &pk_field(&pubkey_of(&other, true)), &v)],
            &P,
            "",
            |_| true,
        )
        .unwrap_err();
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
        let file = parse_records(&[key_rec(&s, true, true)], &P, "", |_| true)
            .expect("ok")
            .0;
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
            // cscript value <len><script>: broken → skipped, not fatal.
            let mut v = pre.clone();
            v.extend(tail);
            assert!(
                parse_records(&[rec("cscript", &[9u8; 20], &v)], &P, "", |_| true).is_ok(),
                "cscript {what}"
            );
            // watchmeta extra <len><script>: broken → skipped, not fatal.
            let mut v = pre.clone();
            v.extend(tail);
            assert!(
                parse_records(&[rec("watchmeta", &v, &meta1)], &P, "", |_| true).is_ok(),
                "watchmeta {what}"
            );
            // name extra <len><addr>: broken → skipped, not fatal.
            let mut v = pre.clone();
            v.extend(tail);
            let mut label = vec![5u8];
            label.extend_from_slice(b"alice");
            assert!(
                parse_records(&[rec("name", &v, &label)], &P, "", |_| true).is_ok(),
                "name {what}"
            );
            // hdchain mnemonic <len><words>: fatal → HdCorrupt.
            let mut v = hd_head.clone();
            v.extend_from_slice(pre);
            v.extend(tail);
            assert!(
                matches!(
                    parse_records(&[rec("hdchain", b"", &v)], &P, "", |_| true),
                    Err(ImportError::HdCorrupt)
                ),
                "hdchain {what}"
            );
            // bestblock value <version><len><hashes>: hint drops to None.
            let mut v = 1i32.to_le_bytes().to_vec();
            v.extend_from_slice(pre);
            v.extend(tail);
            assert!(
                parse_records(&[rec("bestblock", b"", &v)], &P, "", |_| true).is_ok(),
                "bestblock {what}"
            );
            // key value <len><DER>: fatal → KeyCorrupt.
            let mut v = pre.clone();
            v.extend(tail);
            assert!(
                matches!(
                    parse_records(
                        &[rec("key", &pk_field(&pubkey_of(&scalar(0x71), true)), &v)],
                        &P,
                        "",
                        |_| true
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
                    parse_records(&[rec("defaultkey", b"", &v)], &P, "", |_| true),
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
                parse_records(&[rec("keymeta", &[9u8; 20], &v)], &P, "", |_| true).is_ok(),
                "keymeta {what}"
            );
            // hdpubkey extra <len><pubkey>: broken → excluded, not fatal.
            let mut v = pre.clone();
            v.extend(tail);
            assert!(
                parse_records(&[rec("hdpubkey", &v, b"")], &P, "", |_| true).is_ok(),
                "hdpubkey {what}"
            );
        }
        // A hostile TYPE prefix itself: unknown record, never a panic.
        let mut k = vec![0xFFu8];
        k.extend([0xFFu8; 8]);
        k.extend_from_slice(b"key");
        k.extend([7u8; 20]);
        assert!(parse_records(&[(k, Zeroizing::new(vec![7u8; 8]))], &P, "", |_| true).is_ok());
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
        let file = parse_records(&[rec("bestblock", b"", &v)], &P, "", |_| true)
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
        let file = parse_records(&[rec("bestblock", b"", &v)], &P, "", |_| true)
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
            let bdb = read_main(&bytes, |_| false).expect("fixture is a valid bdb");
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
            let _ = parse_records(&records, &P, "", |_| true);
        }
    }
}
