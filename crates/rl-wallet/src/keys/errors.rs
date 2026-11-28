//! Typed errors for the keychain layer (AGENTS rule 5: no panics on data from
//! network or disk — callers always get a [`KeyError`]).

use thiserror::Error;

/// Every fallible keychain operation returns this. Variants carry enough
/// context to be actionable without leaking secret material (rule 8): no
/// seed bytes, no mnemonic words, no private key bytes appear in any
/// message.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum KeyError {
    /// BIP39 mnemonic parsing/derivation failure (bad word count, unknown
    /// word, bad checksum, bad entropy size, …).
    #[error("mnemonic: {0}")]
    Mnemonic(#[from] bip39::Error),

    /// BIP32 extended-key failure (bad base58check version prefix,
    /// derivation overflow, …).
    #[error("extended key: {0}")]
    XKey(#[from] bitcoin::bip32::Error),

    /// Address decode failure (bad checksum, unknown prefix, …).
    #[error("address: {0}")]
    Address(#[from] rl_primitives::DecodeError),

    /// The OS CSPRNG failed while generating a mnemonic (RNG entropy
    /// source unavailable). No secret material is involved.
    #[error("CSPRNG: random generation failed")]
    CspRng,

    /// A private key scalar is malformed (wrong length, zero, out of range).
    /// The offending bytes are deliberately not included.
    #[error("private key: {0}")]
    PrivateKey(&'static str),

    /// An HD seed outside BIP32's 128–512-bit range (BIP32 §3: the seed is
    /// 128 to 512 bits; BIP39 seeds are 64 bytes / 512 bits).
    #[error("HD seed must be 128–512 bits, got {0} bits")]
    SeedLength(usize),

    /// An imported xpub/tpub carries version bytes for a different chain than
    /// the wallet's network parameters (mainnet xprv/xpub vs regtest tprv/tpub).
    #[error("extended-key version prefix does not match chain '{chain}' (got {got}, want {want})")]
    VersionPrefix {
        chain: String,
        got: String,
        want: String,
    },

    /// P6-X62: an address index at or past
    /// [`crate::keys::MAX_DERIVATION_INDEX`]. The wallet never derives that
    /// far; only a changed wallet file asks it to. The index itself is not
    /// echoed.
    #[error("address index past the wallet's limit")]
    IndexLimit,
}
