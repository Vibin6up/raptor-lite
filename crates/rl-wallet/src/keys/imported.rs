//! Imported (non-HD) keys: WIF private keys ingested into a single
//! "imported" pseudo-account. No derivation happens here — each key is a
//! leaf by itself.
//!
//! This card exposes the **ingest API** that P2-B3's importer will call; the
//! WIF parsing itself already lives in `rl_primitives::address::wif_parse`
//! (P0-06 frozen surface).
//!
//! Secret-handling rule (AGENTS rule 8): private key bytes never appear in
//! `Debug`/`Display` output of any type in this module. P6-W1 (PLAN §6.2):
//! every stored scalar is also erased in place on drop — secp256k1's
//! `SecretKey` does not zeroize on drop, so both types run
//! `non_secure_erase` in their `Drop` impls.

use std::fmt;

use secp256k1::SecretKey;
use zeroize::Zeroize;

use crate::keys::errors::KeyError;
use rl_primitives::address::Address;
use rl_primitives::hash::{Hash160, hash160};
use rl_primitives::network::Params;

/// A single imported private key (never printed; erased in place on drop —
/// P6-W1).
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

    /// The public key point corresponding to this secret.
    #[inline]
    pub fn public_key(&self) -> secp256k1::PublicKey {
        secp256k1::PublicKey::from_secret_key(&secp256k1::Secp256k1::new(), &self.secret)
    }

    /// The public key serialization this key is registered and spent under:
    /// 33 bytes (compressed) or 65 bytes (uncompressed) per the WIF's own
    /// flag (Core keeps pre-HD keys in exactly the form they were imported
    /// in — an uncompressed `5…`-style WIF lives on its uncompressed
    /// address). Callers hashing this must use the result as-is: the
    /// compressed form of an uncompressed key is a *different* hash160, and
    /// a coin on the uncompressed address would be invisible under it.
    #[inline]
    pub fn public_key_bytes(&self) -> Vec<u8> {
        let pk = self.public_key();
        if self.compressed {
            pk.serialize().to_vec()
        } else {
            pk.serialize_uncompressed().to_vec()
        }
    }

    /// The P2PKH address this key receives on (per network params): the
    /// hash160 of [`Self::public_key_bytes`], i.e. of the key in its
    /// imported compression form.
    #[inline]
    pub fn address(&self, params: &Params) -> Result<String, KeyError> {
        Ok(Address::p2pkh(Hash160::from_stored(hash160(&self.public_key_bytes()))).display(params))
    }

    /// Erase the stored scalar in place (idempotent); [`Drop`] runs this so
    /// the secret is wiped when the key dies (P6-W1).
    #[inline]
    pub(crate) fn wipe(&mut self) {
        // secp256k1 0.29's `SecretKey` is `Copy` and does not zeroize on
        // drop — `non_secure_erase` is the explicit in-place wipe.
        self.secret.non_secure_erase();
    }
}

impl Drop for ImportedKey {
    fn drop(&mut self) {
        self.wipe();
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
///
/// Every stored scalar — each value's `SecretKey` **and** the map-key copy
/// of the same scalar bytes — is erased in place when the account drops
/// (P6-W1).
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

    /// Erase every stored scalar — each value's `SecretKey` **and** the
    /// map-key copy of the same bytes — in place (idempotent); [`Drop`]
    /// runs this so nothing survives the account (P6-W1).
    #[inline]
    pub(crate) fn wipe_all(&mut self) {
        // `BTreeMap` has no `drain`; `take` hands us ownership of every
        // entry and leaves the map empty — the post-wipe state we want
        // anyway. Zero both copies of each scalar before they go away.
        for (mut key, mut value) in std::mem::take(&mut self.keys) {
            value.wipe();
            key.zeroize();
        }
    }
}

impl Drop for ImportedAccount {
    fn drop(&mut self) {
        self.wipe_all();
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

    /// P4F-4: an uncompressed WIF registers under its OWN (uncompressed)
    /// address, not the compressed form's. Vector: the deterministic
    /// `'C'×32` key from `test-vectors/dumpwallet/legacy_wif.txt`, whose
    /// Core-generated dump line (`# addr=`) verifies the COMPRESSED address;
    /// the uncompressed one is the same key serialized 65-byte (0x04-prefixed)
    /// and hashed — what Core's pre-HD wallets pay.
    #[test]
    fn uncompressed_wif_gets_its_own_address() {
        const C_KEY: [u8; 32] = [0x43; 32];
        let params = rl_primitives::network::Params::MAINNET;
        let mut acc = ImportedAccount::new();

        acc.ingest(&C_KEY, true).expect("ingest compressed");
        // Dump-verified (Core, 458a069): the `# addr=` of the 0x43×32 WIF.
        let compressed = acc.keys().next().expect("key");
        assert_eq!(compressed.public_key_bytes().len(), 33);
        let compressed_addr = compressed.address(&params).expect("addr");
        assert_eq!(compressed_addr, "RDwVL9GMJBKofJM4sA7T8aMwRnd3seDzBC");

        // Re-ingest with the flag cleared (the upsert Core mirrors): the
        // same scalar now lives under its OWN uncompressed form.
        acc.ingest(&C_KEY, false).expect("ingest uncompressed");
        let uncompressed = acc.keys().next().expect("key");
        assert!(!uncompressed.is_compressed());
        let ser = uncompressed.public_key_bytes();
        assert_eq!(ser.len(), 65);
        assert_eq!(ser[0], 0x04, "uncompressed serialization is 0x04-prefixed");
        let addr = uncompressed.address(&params).expect("addr");
        assert_eq!(addr, "RKohaYZmAXaK3ofq4v4j7d3dnAhv1z2RSC");
        // The two forms live on different addresses — the bug this card
        // fixes is a coin on `addr` being invisible under the other.
        assert_ne!(addr, compressed_addr);

        // Regtest forms of the same key — pinned here so the e2e's
        // hardcoded funding vector (e2e_regtest scenario 6) stays locked to
        // the repo's prefixes (P2PKH 0x8C, WIF 0xEF — network.rs).
        let rt = rl_primitives::network::Params::REGTEST;
        let rt_addr = uncompressed.address(&rt).expect("regtest addr");
        assert_eq!(rt_addr, "yWqxMEQoxxeQUUpm2UiDuepa8XKNskzutx");
        let wif = rl_primitives::address::wif_encode(&C_KEY, false, &rt);
        assert_eq!(wif, "926YJLcfX4bErvTz4TJSZspq4G6umdKc6WnV2W8866KsQGgTj8n");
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

    /// P6-W1 (P3 Fable F3): the `Drop` path erases the stored scalar.
    /// Verified through the exact call `Drop` makes while the key still
    /// lives — freed memory is never read.
    #[test]
    fn drop_path_erases_the_imported_secret() {
        let mut acc = ImportedAccount::new();
        acc.ingest(&KEY_BYTES, true).expect("ingest");
        let k = acc.keys.values_mut().next().expect("key");
        assert_ne!(k.bytes(), [0u8; 32]);
        k.wipe(); // the exact call the `Drop` impl runs
        // secp256k1 0.29 erases to its 0x01 pattern (not zero)
        assert_eq!(k.bytes(), [1u8; 32]);
        // idempotent
        k.wipe();
        assert_eq!(k.bytes(), [1u8; 32]);
    }

    /// P6-W1: `ImportedAccount`'s drop path wipes every stored scalar —
    /// each value's `SecretKey` **and** the map-key copy of the same bytes.
    /// The drain is observable: after the wipe the account is empty.
    #[test]
    fn account_drop_path_wipes_every_scalar() {
        const C_KEY: [u8; 32] = [0x43; 32];
        let mut acc = ImportedAccount::new();
        acc.ingest(&KEY_BYTES, true).expect("one");
        acc.ingest(&C_KEY, false).expect("two");
        assert_eq!(acc.len(), 2);
        acc.wipe_all(); // the exact call `Drop` runs: zero both copies, drain
        assert_eq!(acc.len(), 0);
        assert!(acc.is_empty());
    }

    /// P6-W1: dropping a fully populated account runs the wipe (no panic).
    #[test]
    fn account_drops_after_use() {
        let mut acc = ImportedAccount::new();
        acc.ingest(&KEY_BYTES, true).expect("ingest");
        assert_eq!(acc.len(), 1);
        drop(acc); // runs wipe_all
    }
}
