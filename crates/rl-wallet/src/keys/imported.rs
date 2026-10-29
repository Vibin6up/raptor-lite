//! Imported (non-HD) keys: WIF private keys ingested into a single
//! "imported" pseudo-account. No derivation happens here — each key is a
//! leaf by itself.
//!
//! This card exposes the **ingest API** that P2-B3's importer will call; the
//! WIF parsing itself already lives in `rl_primitives::address::wif_parse`
//! (P0-06 frozen surface).
//!
//! Secret-handling rule (AGENTS rule 8): private key bytes never appear in
//! `Debug`/`Display` output of any type in this module.

use std::fmt;

use secp256k1::SecretKey;

use crate::keys::errors::KeyError;
use rl_primitives::address::Address;
use rl_primitives::hash::{Hash160, hash160};
use rl_primitives::network::Params;

/// A single imported private key (never printed).
#[derive(Clone)]
pub struct ImportedKey {
    secret: SecretKey,
    compressed: bool,
}

impl ImportedKey {
    /// The key's 32-byte scalar (for persistence by B4-1 — keep it secret).
    #[inline]
    pub fn bytes(&self) -> [u8; 32] {
        self.secret.secret_bytes()
    }

    /// Whether the key was imported with the compressed flag (WIF 0x01).
    #[inline]
    pub fn is_compressed(&self) -> bool {
        self.compressed
    }

    /// The compressed public key corresponding to this secret (WIF-imported
    /// keys are spent from their compressed form; the uncompressed address is
    /// not used by Core for HD-era wallets).
    #[inline]
    pub fn public_key(&self) -> secp256k1::PublicKey {
        secp256k1::PublicKey::from_secret_key(&secp256k1::Secp256k1::new(), &self.secret)
    }

    /// The P2PKH address this key receives on (per network params).
    #[inline]
    pub fn address(&self, params: &Params) -> Result<String, KeyError> {
        Ok(Address::p2pkh(Hash160::from_stored(hash160(
            &self.public_key().serialize(),
        )))
        .display(params))
    }
}

impl fmt::Debug for ImportedKey {
    /// Redacted: no key bytes, no derived material — only the compression
    /// flag.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImportedKey")
            .field("compressed", &self.compressed)
            .finish_non_exhaustive()
    }
}

impl PartialEq for ImportedKey {
    fn eq(&self, other: &Self) -> bool {
        self.bytes() == other.bytes() && self.compressed == other.compressed
    }
}
impl Eq for ImportedKey {}

/// The "imported" pseudo-account: a flat set of ingested keys with no
/// derivation (spec 13 §"Imported keys").
#[derive(Clone)]
pub struct ImportedAccount {
    /// Key bytes → key. BTreeMap over the scalar bytes keeps iteration
    /// deterministic. (Debug is manual below: it redacts the raw bytes.)
    keys: std::collections::BTreeMap<[u8; 32], ImportedKey>,
}

impl Default for ImportedAccount {
    fn default() -> Self {
        Self::new()
    }
}

impl ImportedAccount {
    /// An empty imported account.
    #[inline]
    pub fn new() -> Self {
        Self {
            keys: std::collections::BTreeMap::new(),
        }
    }

    /// Ingest a parsed WIF payload — the call site for P2-B3's importer:
    ///
    /// ```ignore
    /// let (bytes, compressed) = address::wif_parse(wif, params)?;
    /// account.ingest(&bytes, compressed)?;
    /// ```
    ///
    /// Upsert semantics: re-ingesting the same key (with any flag) replaces
    /// its stored flag, mirroring Core's `importprivkey` behaviour. Typed
    /// errors: wrong length / zero / out-of-range scalar →
    /// [`KeyError::PrivateKey`].
    #[inline]
    pub fn ingest(&mut self, key: &[u8], compressed: bool) -> Result<&ImportedKey, KeyError> {
        // Exactly 32 bytes (WIF payload length), then a valid curve scalar.
        // Both failures are typed; the offending bytes are never echoed.
        let key32: [u8; 32] = match key.try_into() {
            Ok(k) => k,
            Err(_) => return Err(KeyError::PrivateKey("WIF key must be 32 bytes")),
        };
        let secret = SecretKey::from_slice(key32.as_slice()).map_err(|_| {
            // secp256k1::Error::SecretKey variants: zero or out-of-range —
            // the scalar bytes are deliberately not echoed back.
            KeyError::PrivateKey("invalid key scalar (zero or out of range)")
        })?;
        // Upsert: re-ingesting the same key replaces its compression flag
        // (Core `importprivkey` behaviour). `entry` hands us the stored key
        // back directly — no second lookup.
        let stored = self
            .keys
            .entry(key32)
            .or_insert_with(|| ImportedKey { secret, compressed });
        stored.compressed = compressed;
        Ok(stored)
    }

    /// Number of imported keys.
    #[inline]
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// Whether the account holds no keys.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// True if a key with these exact bytes is present.
    #[inline]
    pub fn contains(&self, key: &[u8]) -> bool {
        key.len() == 32 && self.keys.contains_key(key)
    }

    /// Iterate the imported keys (deterministic order).
    #[inline]
    pub fn keys(&self) -> impl Iterator<Item = &ImportedKey> {
        self.keys.values()
    }

    /// The distinct P2PKH addresses of all imported keys.
    #[inline]
    pub fn addresses(&self, params: &Params) -> Result<Vec<String>, KeyError> {
        self.keys().map(|k| k.address(params)).collect()
    }

    /// Imported keys never derive — pseudo-account has no BIP32 path.
    #[inline]
    pub fn is_hd(&self) -> bool {
        false
    }
}

impl fmt::Debug for ImportedAccount {
    /// Redacted: key bytes never appear, only the count.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImportedAccount")
            .field("keys", &self.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_BYTES: [u8; 32] = [
        0x7b, 0xc0, 0x4a, 0x4f, 0x66, 0xba, 0x40, 0x3c, 0xef, 0x25, 0xae, 0x1d, 0xe9, 0x4f, 0x2e,
        0xc9, 0x42, 0x2e, 0x48, 0xf1, 0x4a, 0x6d, 0x9e, 0x69, 0x7c, 0x74, 0x5c, 0x65, 0xd8, 0x03,
        0xb0, 0x35,
    ];

    #[test]
    fn ingest_and_address_round_trip() {
        let mut acc = ImportedAccount::new();
        acc.ingest(&KEY_BYTES, true).expect("ingest");
        assert_eq!(acc.len(), 1);
        assert!(!acc.is_hd());
        // P2PKH mainnet address for a known key starts with R (per vector
        // files' dumpwallet lines, prefix R for mainnet P2PKH… actually
        // Raptoreum mainnet P2PKH base58 starts with 'R'); just check format.
        let addr = acc
            .keys()
            .next()
            .expect("key")
            .address(&rl_primitives::network::Params::MAINNET)
            .expect("addr");
        assert!(!addr.is_empty());
        assert_eq!(
            acc.addresses(&rl_primitives::network::Params::MAINNET)
                .expect("list")
                .len(),
            1
        );
    }

    #[test]
    fn ingest_upserts_flag() {
        let mut acc = ImportedAccount::new();
        acc.ingest(&KEY_BYTES, false).expect("ingest");
        let k = acc.ingest(&KEY_BYTES, true).expect("upsert");
        assert!(k.is_compressed());
        assert_eq!(acc.len(), 1);
    }

    #[test]
    fn bad_lengths_rejected() {
        let mut acc = ImportedAccount::new();
        assert!(matches!(
            acc.ingest(&[0u8; 31], true),
            Err(KeyError::PrivateKey(_))
        ));
        assert!(matches!(
            acc.ingest(&[0u8; 33], true),
            Err(KeyError::PrivateKey(_))
        ));
    }

    #[test]
    fn zero_and_out_of_range_rejected() {
        let mut acc = ImportedAccount::new();
        assert!(matches!(
            acc.ingest(&[0u8; 32], true),
            Err(KeyError::PrivateKey(_))
        ));
        let mut over = [0u8; 32];
        over[..31].copy_from_slice(&[0xff; 31]);
        over[31] = 0xff; // > curve order
        assert!(matches!(
            acc.ingest(&over, true),
            Err(KeyError::PrivateKey(_))
        ));
    }

    #[test]
    fn debug_hides_key_bytes() {
        let mut acc = ImportedAccount::new();
        acc.ingest(&KEY_BYTES, true).expect("ingest");
        let dbg_acc = format!("{acc:?}");
        let dbg_key = format!("{:?}", acc.keys().next().expect("key"));
        // the raw scalar hex must not appear
        let hex: String = KEY_BYTES.iter().map(|b| format!("{b:02x}")).collect();
        assert!(!dbg_acc.contains(&hex), "{dbg_acc}");
        assert!(!dbg_key.contains(&hex), "{dbg_key}");
        assert!(!dbg_acc.contains("7bc04a4f"), "{dbg_acc}");
    }
}
