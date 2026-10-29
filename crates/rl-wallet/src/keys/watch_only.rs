//! Watch-only wallet: import the **account-level** extended public key
//! (`m/44'/{coin'}/{account'}` — export it with
//! [`crate::keys::derivation::Keychain::xpub_for_account`]) and derive
//! addresses from public material only. No private key ever enters this
//! type: [`WatchOnly::has_private_keys`] is always `false`, so the store
//! layer (P2-B4-1) can prove an imported xpub contributed no secrets.
//!
//! Why account-level, not master-level: the `44'/{coin'}/{account'}` steps
//! are hardened, and BIP32 forbids deriving a hardened child from the
//! parent's *public* key alone (`ckd_pub` returns
//! `CannotDeriveFromHardenedKey`). A master xpub is therefore a dead end
//! for address derivation; the account xpub sits just above the first
//! non-hardened step (`{chain}/{index}`), from which every address the
//! wallet can spend from is publicly derivable and matches the full
//! keychain exactly (asserted in the vector tests).
//!
//! Cross-network import is a typed error ([`KeyError::VersionPrefix`]):
//! mainnet xpubs carry the `0x0488B21E` version, regtest tpubs
//! `0x04358393`.

use rl_primitives::address::Address;
use rl_primitives::hash::{Hash160, hash160};
use rl_primitives::network::Params;
use secp256k1::Secp256k1;

use crate::keys::errors::KeyError;

use super::derivation::network_kind;
use bitcoin::bip32::{ChildNumber, DerivationPath, Xpub};

/// A wallet that can derive and list addresses but never sign.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchOnly {
    /// The imported account-level xpub: `m/44'/{coin'}/{account'}`.
    root: Xpub,
    /// The BIP44 account this xpub encodes (account 0 = the default wallet).
    account: u32,
}

impl WatchOnly {
    /// Import an account-level extended public key.
    ///
    /// # Errors
    ///
    /// [`KeyError::XKey`] if the string is not a parseable extended public
    /// key, [`KeyError::VersionPrefix`] if its version bytes belong to a
    /// different chain than `params`.
    pub fn from_xpub(s: &str, account: u32, params: &Params) -> Result<Self, KeyError> {
        let root: Xpub = s
            .parse()
            .map_err(|_| KeyError::PrivateKey("not a parseable extended public key (xpub/tpub)"))?;
        let want = network_kind(params);
        if root.network != want {
            return Err(KeyError::VersionPrefix {
                chain: params.chain.name().to_string(),
                got: format!("{:?}", root.network),
                want: format!("{want:?}"),
            });
        }
        Ok(Self { root, account })
    }

    /// The imported account-level xpub (public material only).
    #[inline]
    pub fn root(&self) -> &Xpub {
        &self.root
    }

    /// The BIP44 account this xpub encodes.
    #[inline]
    pub fn account(&self) -> u32 {
        self.account
    }

    /// The public derivation path `{chain}/{index}` relative to the
    /// account xpub (all non-hardened steps).
    #[inline]
    pub fn path(&self, internal: bool, index: u32) -> Result<DerivationPath, KeyError> {
        let chain =
            ChildNumber::from_normal_idx(if internal { 1 } else { 0 }).map_err(KeyError::XKey)?;
        let idx = ChildNumber::from_normal_idx(index).map_err(KeyError::XKey)?;
        let nums = [chain, idx];
        Ok(DerivationPath::from(nums.as_slice()))
    }

    /// Derive the leaf xpub for `{chain}/{index}` — identical to what the
    /// full keychain derives at `m/44'/{coin'}/{account'}/{chain}/{index}`.
    #[inline]
    pub fn derive_pub_key(&self, internal: bool, index: u32) -> Result<Xpub, KeyError> {
        let secp = Secp256k1::new();
        self.root
            .derive_pub(&secp, &self.path(internal, index)?)
            .map_err(KeyError::XKey)
    }

    /// The P2PKH address at `{chain}/{index}` under this network's
    /// parameters.
    #[inline]
    pub fn address(&self, internal: bool, index: u32, params: &Params) -> Result<String, KeyError> {
        let pk = self.derive_pub_key(internal, index)?.public_key;
        let hash = Hash160::from_stored(hash160(&pk.serialize()));
        Ok(Address::p2pkh(hash).display(params))
    }

    /// The first `count` addresses on one chain (external = receive
    /// addresses, internal = change).
    #[inline]
    pub fn list_addresses(
        &self,
        internal: bool,
        count: u32,
        params: &Params,
    ) -> Result<Vec<String>, KeyError> {
        (0..count)
            .map(|i| self.address(internal, i, params))
            .collect()
    }

    /// Always `false` — a watch-only import holds no private keys.
    #[inline]
    pub fn has_private_keys(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::derivation::Keychain;

    const MAINNET: Params = Params::MAINNET;
    const REGTEST: Params = Params::REGTEST;

    fn keychain_mainnet() -> Keychain {
        Keychain::from_seed(&[0u8; 64], &MAINNET).expect("master")
    }

    #[test]
    fn watch_only_matches_keychain_addresses() {
        let kc = keychain_mainnet();
        let wo = WatchOnly::from_xpub(&kc.xpub_for_account(0).unwrap().to_string(), 0, &MAINNET)
            .expect("import");
        assert!(!wo.has_private_keys());
        assert_eq!(wo.account(), 0);
        for i in 0..5u32 {
            assert_eq!(
                wo.address(false, i, &MAINNET).expect("addr"),
                kc.address(0, false, i, &MAINNET).expect("addr")
            );
            assert_eq!(
                wo.address(true, i, &MAINNET).expect("addr"),
                kc.address(0, true, i, &MAINNET).expect("addr")
            );
        }
        // leaf xpubs are byte-identical too
        assert_eq!(
            wo.derive_pub_key(false, 3).expect("leaf"),
            kc.derive_pub_key(0, false, 3).expect("leaf")
        );
    }

    #[test]
    fn cross_network_import_rejected() {
        let kc = keychain_mainnet();
        let x = kc.xpub_for_account(0).expect("xpub").to_string();
        assert!(x.starts_with("xpub"));
        // mainnet xpub into a regtest wallet → typed VersionPrefix
        assert!(matches!(
            WatchOnly::from_xpub(&x, 0, &REGTEST),
            Err(KeyError::VersionPrefix { .. })
        ));
        // and a regtest tpub into a mainnet wallet
        let rt = Keychain::from_seed(&[0u8; 64], &REGTEST)
            .expect("regtest master")
            .xpub_for_account(0)
            .expect("tpub")
            .to_string();
        assert!(rt.starts_with("tpub"));
        assert!(matches!(
            WatchOnly::from_xpub(&rt, 0, &MAINNET),
            Err(KeyError::VersionPrefix { .. })
        ));
    }

    #[test]
    fn garbage_import_rejected() {
        assert!(matches!(
            WatchOnly::from_xpub("not an xpub at all", 0, &MAINNET),
            Err(KeyError::PrivateKey(_))
        ));
    }

    #[test]
    fn list_addresses_counts_and_ordering() {
        let wo = WatchOnly::from_xpub(
            &keychain_mainnet()
                .xpub_for_account(0)
                .expect("xpub")
                .to_string(),
            0,
            &MAINNET,
        )
        .expect("import");
        let ext = wo.list_addresses(false, 3, &MAINNET).expect("list");
        let int = wo.list_addresses(true, 3, &MAINNET).expect("list");
        assert_eq!(ext.len(), 3);
        assert_eq!(int.len(), 3);
        assert_ne!(ext[0], int[0], "external and internal chains differ");
        for a in ext.iter().chain(int.iter()) {
            assert!(a.len() >= 20 && a.len() <= 40, "odd address length: {a}");
        }
    }
}
