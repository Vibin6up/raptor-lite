//! BIP32/44 HD key derivation for Raptoreum (spec 13).
//!
//! Paths are `m/{44'}/{coin'}/{account'}/{internal}/{index}` where:
//!
//! * `44'` — BIP44 purpose (hardened);
//! * `coin'` — BIP44 coin type **per network**: mainnet `200'` (spec 13;
//!   matches the `bip44_and_bip32_prefixes_per_core` oracle test in
//!   rl-primitives), regtest `1'` (Core `chainparams.cpp` `nExtCoinType = 1`
//!   in `CRegTestParams` — what our acceptance vectors use), testnet `10227'`
//!   is *not* implemented (spec 01: do not depend on testnet);
//! * `account'` — hardened account;
//! * `internal` — chain position 0 (external) / 1 (internal, change);
//! * `index` — non-hardened address index.
//!
//! Extended-key encodings use Core's per-network version bytes: mainnet
//! `xprv`/`xpub`, regtest `tprv`/`tpub` (the P0-06 oracle test pins these
//! prefixes against `raptoreumd`).

use std::collections::BTreeMap;

use bitcoin::NetworkKind;
use bitcoin::bip32::{ChildNumber, DerivationPath, Xpriv, Xpub};
use secp256k1::Secp256k1;

use crate::keys::errors::KeyError;
use crate::keys::mnemonic::Mnemonic;
use rl_primitives::address::Address;
use rl_primitives::hash::{Hash160, hash160};
use rl_primitives::network::{Chain, Params};

/// Map a network's `Chain` to the `bitcoin` network kind whose extended-key
/// version bytes Core uses for that chain (mainnet `xprv/xpub`, regtest
/// `tprv/tpub`).
#[inline]
pub fn network_kind(params: &Params) -> NetworkKind {
    match params.chain {
        Chain::Mainnet => NetworkKind::Main,
        Chain::Regtest => NetworkKind::Test,
    }
}

/// The external/internal chain counters for one account, mirroring Core's
/// dumpwallet lines (`# external chain counter:` / `# internal chain
/// counter:`). Each field is the next index to use (how many addresses have
/// been allocated on that chain so far).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AccountCounters {
    /// Next external-chain (receive) index.
    pub external: u32,
    /// Next internal-chain (change) index.
    pub internal: u32,
}

/// A BIP32/44 keychain rooted at a master extended private key.
///
/// Built from a raw seed ([`Keychain::from_seed`] — the path Raptoreum Core
/// uses when given `-hdseed`) or a mnemonic
/// ([`Keychain::from_mnemonic`] — the default wallet path via `-mnemonic`).
/// The root key is kept out of all `Debug` output (AGENTS rule 8) and is
/// erased in place when the keychain drops (P6-W1): secp256k1's `SecretKey`
/// does not zeroize on drop, so `Drop` runs `non_secure_erase` on the stored
/// master scalar.
#[derive(Clone)]
pub struct Keychain {
    network: NetworkKind,
    coin_type: u32,
    master: Xpriv,
    accounts: BTreeMap<u32, AccountCounters>,
}

impl Keychain {
    /// Derive the master key from a raw seed ([`Keychain::from_seed`] — the
    /// path Raptoreum Core uses when given `-hdseed`) or a mnemonic
    /// ([`Keychain::from_mnemonic`] — the default wallet path via
    /// `-mnemonic`).
    ///
    /// BIP32 requires the seed to be 128–512 bits; anything else is a typed
    /// [`KeyError::SeedLength`] (the `bitcoin::bip32` crate silently accepts
    /// any length, so the check lives here).
    #[inline]
    pub fn from_seed(seed: &[u8], params: &Params) -> Result<Self, KeyError> {
        if !(16..=64).contains(&seed.len()) {
            return Err(KeyError::SeedLength(seed.len() * 8));
        }
        let network = network_kind(params);
        let master = Xpriv::new_master(network, seed).map_err(KeyError::XKey)?;
        Ok(Self {
            network,
            coin_type: params.bip44_coin_type,
            master,
            accounts: BTreeMap::new(),
        })
    }

    /// Convenience: seed from a mnemonic + passphrase (empty passphrase =
    /// Core's default HD seed).
    #[inline]
    pub fn from_mnemonic(
        m: &Mnemonic,
        passphrase: &str,
        params: &Params,
    ) -> Result<Self, KeyError> {
        // The Zeroizing seed (P6-W1) is borrowed for the derivation and
        // wiped at the end of the statement — the master copy lives on.
        Self::from_seed(m.seed(passphrase).as_slice(), params)
    }

    /// The master xprv (for backup/export; never log it).
    ///
    /// Returns a `Copy` of the master — the copy itself is not erased
    /// (secp256k1's `SecretKey` is `Copy` and does not zeroize on drop);
    /// the *stored* master is erased when this keychain drops (P6-W1).
    #[inline]
    pub fn xprv(&self) -> Xpriv {
        self.master
    }

    /// The master xpub (public material only).
    #[inline]
    pub fn xpub(&self) -> Xpub {
        Xpub::from_priv(&Secp256k1::new(), &self.master)
    }

    /// The account-level xpub `m/{44'}/{coin'}/{account'}` — the export for
    /// watch-only wallets. A master-level xpub cannot be derived further
    /// (the 44'/coin'/account' steps are hardened), so watch-only import
    /// takes the account xpub, from which every `{chain}/{index}` step is
    /// public and matches private derivation exactly.
    #[inline]
    pub fn xpub_for_account(&self, account: u32) -> Result<Xpub, KeyError> {
        let secp = Secp256k1::new();
        Ok(Xpub::from_priv(&secp, &self.derive_account(account)?))
    }

    /// The BIP44 coin type in effect for this keychain's network.
    #[inline]
    pub fn coin_type(&self) -> u32 {
        self.coin_type
    }

    /// The full BIP44 path `m/{44'}/{coin'}/{account'}/{internal}/{index}`.
    /// Fails with [`KeyError::XKey`] for child indices ≥ 2³¹ (which cannot be
    /// normal child numbers).
    #[inline]
    pub fn path(
        &self,
        account: u32,
        internal: bool,
        index: u32,
    ) -> Result<DerivationPath, KeyError> {
        let chain = ChildNumber::from_normal_idx(u32::from(internal)).map_err(KeyError::XKey)?;
        let idx = ChildNumber::from_normal_idx(index).map_err(KeyError::XKey)?;
        let nums = [
            ChildNumber::Hardened { index: 44 },
            ChildNumber::from_hardened_idx(self.coin_type).map_err(KeyError::XKey)?,
            ChildNumber::from_hardened_idx(account).map_err(KeyError::XKey)?,
            chain,
            idx,
        ];
        Ok(DerivationPath::from(nums.as_slice()))
    }

    /// The account path `m/{44'}/{coin'}/{account'}`.
    #[inline]
    pub fn account_path(&self, account: u32) -> Result<DerivationPath, KeyError> {
        let nums = [
            ChildNumber::Hardened { index: 44 },
            ChildNumber::from_hardened_idx(self.coin_type).map_err(KeyError::XKey)?,
            ChildNumber::from_hardened_idx(account).map_err(KeyError::XKey)?,
        ];
        Ok(DerivationPath::from(nums.as_slice()))
    }

    /// Derive the account-level xprv `m/{44'}/{coin'}/{account'}`.
    #[inline]
    pub fn derive_account(&self, account: u32) -> Result<Xpriv, KeyError> {
        let secp = Secp256k1::new();
        Ok(self
            .master
            .derive_priv(&secp, &self.account_path(account)?)?)
    }

    /// Derive the leaf xprv at the full BIP44 path.
    #[inline]
    pub fn derive_key(&self, account: u32, internal: bool, index: u32) -> Result<Xpriv, KeyError> {
        let secp = Secp256k1::new();
        Ok(self
            .master
            .derive_priv(&secp, &self.path(account, internal, index)?)?)
    }

    /// Derive the leaf xpub. Derived from the *private* leaf and converted
    /// (a hardened path cannot be derived from a public parent — BIP32
    /// `ckd_pub` rejects it), so the result is byte-identical to the
    /// private leaf's public key.
    #[inline]
    pub fn derive_pub_key(
        &self,
        account: u32,
        internal: bool,
        index: u32,
    ) -> Result<Xpub, KeyError> {
        let secp = Secp256k1::new();
        Ok(Xpub::from_priv(
            &secp,
            &self.derive_key(account, internal, index)?,
        ))
    }

    /// The leaf's compressed public key (33 bytes when serialized).
    #[inline]
    pub fn pubkey_at(
        &self,
        account: u32,
        internal: bool,
        index: u32,
    ) -> Result<secp256k1::PublicKey, KeyError> {
        Ok(self.derive_pub_key(account, internal, index)?.public_key)
    }

    /// The P2PKH address string for a leaf (spec 13: base58check P2PKH only).
    #[inline]
    pub fn address(
        &self,
        account: u32,
        internal: bool,
        index: u32,
        params: &Params,
    ) -> Result<String, KeyError> {
        let pk = self.pubkey_at(account, internal, index)?;
        Ok(Address::p2pkh(Hash160::from_stored(hash160(&pk.serialize()))).display(params))
    }

    /// Counters for an account (zeroed for accounts not yet touched).
    #[inline]
    pub fn counters(&self, account: u32) -> AccountCounters {
        self.accounts.get(&account).copied().unwrap_or_default()
    }

    /// Next address index on a chain of an account.
    #[inline]
    pub fn next_index(&self, account: u32, internal: bool) -> u32 {
        let c = self.counters(account);
        if internal { c.internal } else { c.external }
    }

    /// Record that a leaf at `index` has been allocated/used; the counter
    /// becomes `max(counter, index + 1)` (Core's dumpwallet counters count
    /// how many keys were created per chain).
    #[inline]
    pub fn advance(&mut self, account: u32, internal: bool, index: u32) {
        let c = self.accounts.entry(account).or_default();
        let next = index.saturating_add(1);
        if internal {
            c.internal = c.internal.max(next);
        } else {
            c.external = c.external.max(next);
        }
    }

    /// Erase the stored master scalar in place (idempotent); [`Drop`] runs
    /// this so the secret is wiped when the keychain dies (P6-W1).
    #[inline]
    pub(crate) fn wipe_master_secret(&mut self) {
        // secp256k1 0.29's `SecretKey` is `Copy` and does not zeroize on
        // drop — `non_secure_erase` is the explicit in-place wipe.
        self.master.private_key.non_secure_erase();
    }
}

impl Drop for Keychain {
    fn drop(&mut self) {
        self.wipe_master_secret();
    }
}

impl std::fmt::Debug for Keychain {
    /// Redacted: the root private key never appears; only public shape info
    /// (network kind, coin type, number of accounts with counters).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Keychain")
            .field("network", &format_args!("{:?}", self.network))
            .field("coin_type", &self.coin_type)
            .field("accounts", &self.accounts.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_primitives::network::Params;
    use std::str::FromStr;

    /// The frozen per-chain params (rl-primitives P0-06).
    const MAINNET: Params = Params::MAINNET;
    const REGTEST: Params = Params::REGTEST;

    /// The official BIP39 256-bit vector (entropy 0x8080…80, 24 words —
    /// checksum-verified; TREZOR seed c0c519bd…). This exact mnemonic is also
    /// the one the raptoreumd capture vectors use (see
    /// `test-vectors/keys/mainnet_derivation.json`).
    const M24: &str = "letter advice cage absurd amount doctor acoustic avoid letter advice cage absurd amount doctor acoustic avoid letter advice cage absurd amount doctor acoustic bless";

    #[test]
    fn path_shape_is_bip44() {
        let kc = Keychain::from_seed(&[0u8; 64], &MAINNET).expect("master");
        // bitcoin 0.32's `DerivationPath` Display omits the leading "m/";
        // the steps are exactly the BIP44 form 44'/coin'/acct'/chain/index.
        assert_eq!(
            kc.path(0, false, 0).expect("path").to_string(),
            "44'/200'/0'/0/0"
        );
        assert_eq!(
            kc.path(0, true, 7).expect("path").to_string(),
            "44'/200'/0'/1/7"
        );
        assert_eq!(kc.account_path(1).expect("path").to_string(), "44'/200'/1'");
    }

    #[test]
    fn regtest_uses_coin_type_1() {
        let kc = Keychain::from_seed(&[0u8; 64], &REGTEST).expect("master");
        assert_eq!(kc.coin_type(), 1);
        assert_eq!(
            kc.path(0, false, 0).expect("path").to_string(),
            "44'/1'/0'/0/0"
        );
    }

    #[test]
    fn mainnet_prefixes_are_xprv_xpub() {
        let kc = Keychain::from_seed(&[0u8; 64], &MAINNET).expect("master");
        assert!(kc.xprv().to_string().starts_with("xprv"));
        assert!(kc.xpub().to_string().starts_with("xpub"));
    }

    #[test]
    fn regtest_prefixes_are_tprv_tpub() {
        let kc = Keychain::from_seed(&[0u8; 64], &REGTEST).expect("master");
        assert!(kc.xprv().to_string().starts_with("tprv"));
        assert!(kc.xpub().to_string().starts_with("tpub"));
    }

    #[test]
    fn mnemonic_path_matches_seed_path() {
        let m = Mnemonic::from_words(M24).expect("vector mnemonic");
        let kc = Keychain::from_mnemonic(&m, "TREZOR", &MAINNET).expect("keychain");
        assert!(kc.xprv().to_string().starts_with("xprv"));
        // the TREZOR-seed master is xprv9s21ZrQH143K3CSn... (bip39.json row)
        assert!(kc.xprv().to_string().starts_with("xprv9s21ZrQH143K3CSn"));
    }

    #[test]
    fn counters_track_allocation() {
        let mut kc = Keychain::from_seed(&[0u8; 64], &MAINNET).expect("master");
        assert_eq!(kc.next_index(0, false), 0);
        kc.advance(0, false, 0);
        kc.advance(0, false, 2);
        assert_eq!(kc.next_index(0, false), 3);
        assert_eq!(kc.next_index(0, true), 0);
        kc.advance(0, true, 9);
        assert_eq!(kc.next_index(0, true), 10);
        // older indices don't move the counter back
        kc.advance(0, false, 1);
        assert_eq!(kc.next_index(0, false), 3);
    }

    #[test]
    fn debug_hides_root_key() {
        let kc = Keychain::from_seed(&[0u8; 64], &MAINNET).expect("master");
        let xprv = kc.xprv().to_string();
        let dbg = format!("{kc:?}");
        assert!(!dbg.contains(&xprv), "Debug leaks xprv: {dbg}");
        assert!(!xprv.is_empty());
    }

    #[test]
    fn xpub_round_trips_through_string() {
        let kc = Keychain::from_seed(&[0u8; 64], &MAINNET).expect("master");
        let s = kc.xpub().to_string();
        let back = Xpub::from_str(&s).expect("parse back");
        assert_eq!(back, kc.xpub());
    }

    #[test]
    fn invalid_seed_length_rejected() {
        // BIP32: seeds are 128–512 bits. 32 bytes (256 bits) is legal;
        // outside the window it must be a typed error.
        assert!(matches!(
            Keychain::from_seed(&[0u8; 15], &MAINNET),
            Err(KeyError::SeedLength(120))
        ));
        assert!(matches!(
            Keychain::from_seed(&[0u8; 65], &MAINNET),
            Err(KeyError::SeedLength(520))
        ));
        assert!(Keychain::from_seed(&[0u8; 16], &MAINNET).is_ok());
        assert!(Keychain::from_seed(&[0u8; 32], &MAINNET).is_ok());
        assert!(Keychain::from_seed(&[0u8; 64], &MAINNET).is_ok());
    }

    #[test]
    fn index_overflow_is_typed_error() {
        let kc = Keychain::from_seed(&[0u8; 64], &MAINNET).expect("master");
        assert!(matches!(kc.path(0, false, 1 << 31), Err(KeyError::XKey(_))));
    }

    /// P6-W1 (P3 Fable F3): the `Drop` impl erases the stored master scalar.
    /// Verified through the exact call `Drop` makes while the keychain still
    /// lives — freed memory is never read.
    #[test]
    fn drop_path_erases_the_stored_master_scalar() {
        let mut kc = Keychain::from_seed(&[2u8; 32], &MAINNET).expect("master");
        let before = kc.master.private_key.secret_bytes();
        assert_ne!(before, [1u8; 32]);
        kc.wipe_master_secret(); // the exact call `Drop` runs
        // secp256k1 0.29 erases to its 0x01 pattern (not zero)
        assert_eq!(kc.master.private_key.secret_bytes(), [1u8; 32]);
        // idempotent
        kc.wipe_master_secret();
        assert_eq!(kc.master.private_key.secret_bytes(), [1u8; 32]);
    }

    /// P6-W1: dropping a keychain runs the wipe (no panic; the public face
    /// still works up to the drop).
    #[test]
    fn keychain_drops_after_use() {
        let mut kc = Keychain::from_seed(&[0u8; 64], &REGTEST).expect("master");
        assert!(kc.xprv().to_string().starts_with("tprv"));
        kc.advance(0, false, 0);
        drop(kc); // runs wipe_master_secret
    }
}
