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
