//! Typed errors for the import surface (AGENTS rule 5: no panics on data
//! from disk or network — every importer returns an [`ImportError`]).
//!
//! Secret-handling rule (AGENTS rule 8): no mnemonic words, seeds, WIFs or
//! key bytes appear in any message; line numbers and structural detail are
//! enough to locate the fault.

use thiserror::Error;

/// Every fallible import operation returns this.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ImportError {
    /// The dump file bytes are not valid UTF-8 (`offset` = first invalid
    /// byte).
    #[error("dump file is not valid UTF-8 (first invalid byte at offset {offset})")]
    InvalidUtf8 { offset: usize },

    /// A line the parser does not recognise, in the wrong phase, or in a
    /// shape the format forbids. `line` is 1-based.
    #[error("malformed dump line {line}: {detail}")]
    MalformedLine { line: usize, detail: String },

    /// A timestamp in the file is not `YYYY-MM-DDTHH:MM:SSZ` (or a value
    /// outside the representable range). `line` is 1-based (0 for the
    /// standalone timestamp API).
    #[error("bad timestamp {ts:?} at line {line}: {detail}")]
    Timestamp {
        line: usize,
        ts: String,
        detail: String,
    },

    /// A WIF private key will not decode (bad base58, bad checksum, wrong
    /// prefix or payload length). Key material is never echoed.
    #[error("WIF at line {line}: {detail}")]
    Wif { line: usize, detail: String },

    /// A BIP32 extended key in the file (`# extended private/public
    /// masterkey`) does not parse, or belongs to another chain.
    #[error("extended key at line {line}: {detail}")]
    XKey { line: usize, detail: String },

    /// The `# mnemonic:` line does not validate as a BIP39 mnemonic
    /// (word count / vocabulary / checksum — B2's `Mnemonic` does the
    /// parsing; this variant only carries its typed failure forward).
    #[error("mnemonic at line {line}: {detail}")]
    Mnemonic { line: usize, detail: String },

    /// The `# HD seed:` line is not hex, or is outside BIP32's 128–512-bit
    /// seed range.
    #[error("HD seed at line {line}: {detail}")]
    Seed { line: usize, detail: String },

    /// A chain-counter line does not carry a non-negative integer.
    #[error("chain counter at line {line}: {detail}")]
    Counter { line: usize, detail: String },

    /// A WIF line's `# addr=` value does not match the P2PKH address of the
    /// decoded key (the dump is internally inconsistent).
    #[error("address mismatch at line {line}: WIF address != `# addr=` value")]
    AddressMismatch { line: usize },

    /// A script line's `# addr=` value does not match the P2SH address of
    /// the script bytes.
    #[error("script address mismatch at line {line}: P2SH address != `# addr=` value")]
    ScriptAddressMismatch { line: usize },

    /// The `wallet.dat` file layer is not a readable Berkeley DB 4.8 btree
    /// environment (P7-W1b). `detail` is the `bdb` reader's typed failure
    /// text — file bytes are never echoed.
    #[error("wallet.dat file: {detail}")]
    BdbFile { detail: String },

    /// A record the reader parses in full (a "needed" type) whose value is
    /// truncated or internally inconsistent (P7-W1b). `rtype` is the
    /// record's type string — public metadata, never secret material.
    #[error("wallet.dat record of type `{rtype}` is malformed")]
    MalformedRecord { rtype: &'static str },

    /// The encrypted wallet's password does not open it (P7-W1c): no
    /// `mkey` record's derived key opened the first `ckey` (or the
    /// CheckKey round trip), including bad padding and a key that does not
    /// match its public key. One error for all of them — no key material
    /// is named, so this is the only thing the caller may say.
    #[error("wallet.dat: wrong password")]
    WrongPassword,

    /// Two `mkey` records carry the same `nID` (P7-W1c) — Core calls this
    /// a damaged wallet ("duplicate CMasterKey id", walletdb.cpp:406-409).
    #[error("wallet.dat carries two master-key records with id {id}")]
    DuplicateMkey { id: u32 },

    /// An `mkey` record's `nDerivationMethod` is not 0 (P7-W1c): method 0
    /// is the only one this build implements (Core's SetKey refuses the
    /// others, crypter.cpp:60-101).
    #[error("wallet.dat master-key record uses unsupported derivation method {method}")]
    UnsupportedMethod { method: u32 },

    /// An `mkey` record's `nDeriveIterations` is unusable (P7-W1c): 0, or
    /// above the 100,000,000 cap a crafted file must not cross (it would
    /// hang the app). Refused before any SHA runs.
    #[error("wallet.dat master-key record has an unusable iteration count")]
    BadKdfIterations { iterations: u32 },

    /// The caller cancelled the (slow) key derivation (P7-W1c) through its
    /// progress callback.
    #[error("wallet.dat import cancelled")]
    Cancelled,

    /// Plain `key` records beside crypted ones (`ckey` or `chdchain`) — Core
    /// never leaves both on disk, so the file is a torn encrypt (P7-W1b, W0
    /// P8).
    #[error("wallet.dat carries both plain key and ckey records")]
    MixedKeyCkey,

    /// An old `wkey` record is present — Core refuses to load such a
    /// wallet ("try loading with version 0.17") (P7-W1b).
    #[error("wallet.dat carries an unsupported wkey record")]
    Wkey,

    /// `minversion` names a feature newer than the newest this build knows
    /// (`FEATURE_LATEST`, 120200 in Core) (P7-W1b).
    #[error(
        "wallet.dat requires features newer than this build (minversion {minversion} > {latest})"
    )]
    TooNew { minversion: i32, latest: i32 },

    /// A `key` or `ckey` record whose private key will not parse (P7-W1b,
    /// P7-W1c): for a `key`, not the 214/279-byte DER form, a broken DER
    /// prefix, or a scalar that fails secp256k1 verification; for a
    /// `ckey`, a broken crypted scalar (bad padding, wrong length, invalid
    /// scalar). No bytes are echoed.
    #[error("wallet.dat key record carries a corrupt private key")]
    KeyCorrupt,

    /// A `key` or `ckey` record's public key does not match its private
    /// key — the point is always derived and compared, even when the
    /// stored hash matches (P7-W1b; P7-W1c for every crypted key).
    #[error("wallet.dat key record: derived public key does not match")]
    KeyPubkeyMismatch,

    /// A `key` record's stored 32-byte hash does not equal
    /// `Hash(pubkey || privkey)` (P7-W1b).
    #[error("wallet.dat key record: stored hash does not match")]
    KeyHashMismatch,

    /// An `hdchain` or `chdchain` record is damaged (P7-W1b; P7-W1c):
    /// wrong version, seed that does not match its stored id, truncated
    /// value, or — for a `chdchain` — a crypted field that will not
    /// decrypt with the selected master key.
    #[error("wallet.dat hdchain record is damaged")]
    HdCorrupt,

    /// The file holds no private key and no HD chain (an empty or a
    /// watch-only wallet): there is nothing to restore (P6-X148).
    #[error("wallet.dat holds no private keys, so there is nothing to restore")]
    NoPrivateKeys,
}

impl From<crate::keys::errors::KeyError> for ImportError {
    /// Fold B2's key-layer typed errors into the importer's error type
    /// (mnemonic / extended-key / WIF decode failures share one surface).
    /// Line context is lost in this fold; callers that need a line number
    /// map the error by hand.
    fn from(e: crate::keys::errors::KeyError) -> Self {
        match e {
            crate::keys::errors::KeyError::Mnemonic(m) => ImportError::Mnemonic {
                line: 0,
                detail: m.to_string(),
            },
            crate::keys::errors::KeyError::XKey(x) => ImportError::XKey {
                line: 0,
                detail: x.to_string(),
            },
            crate::keys::errors::KeyError::Address(a) => ImportError::Wif {
                line: 0,
                detail: a.to_string(),
            },
            crate::keys::errors::KeyError::CspRng => ImportError::Wif {
                line: 0,
                detail: "CSPRNG unavailable".into(),
            },
            crate::keys::errors::KeyError::PrivateKey(msg) => ImportError::Wif {
                line: 0,
                detail: msg.into(),
            },
            crate::keys::errors::KeyError::SeedLength(bits) => ImportError::Seed {
                line: 0,
                detail: format!("seed is {bits} bits; BIP32 allows 128–512"),
            },
            crate::keys::errors::KeyError::VersionPrefix { chain, got, want } => {
                ImportError::XKey {
                    line: 0,
                    detail: format!("version prefix for '{chain}' is {got}, wallet wants {want}"),
                }
            }
            // P6-X62: no importer derives that far; folded like the other
            // extended-key failures, with the key layer's own text.
            e @ crate::keys::errors::KeyError::IndexLimit => ImportError::XKey {
                line: 0,
                detail: e.to_string(),
            },
        }
    }
}

impl From<super::bdb::BdbError> for ImportError {
    /// Fold the file-layer reader's typed errors into the importer's error
    /// type (P7-W1b): the message is static text, never file content.
    fn from(e: super::bdb::BdbError) -> Self {
        ImportError::BdbFile {
            detail: e.to_string(),
        }
    }
}
