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

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;

use rl_primitives::address::Address;
use rl_primitives::hash::{Hash160, hash160};
use rl_primitives::network::Params;
use secp256k1::Secp256k1;

use crate::keys::errors::KeyError;

use super::derivation::network_kind;
use super::gap::MAX_DERIVATION_INDEX;
use bitcoin::bip32::{ChildNumber, DerivationPath, Xpub};

/// P6-F016 (Fable finding 016): the derived-address index for one
/// account.
///
/// One instance per wallet (held lazily by [`WatchOnly`]), built once
/// from the account xpub and extended in place when the scan window
/// grows — so `watch_set`, `mark_paid` and the send `keymap` stop
/// re-deriving every address from scratch on every use (a restore's
/// cost used to grow with payments × addresses). The two chain-level
/// xpubs are derived once (`root/0`, `root/1`); each index then costs a
/// single `ckd_pub` step inside one shared verification context per
/// extension call.
///
/// Public data only (hash160s and indices) — safe to hold across a
/// vault lock, exactly like its [`WatchOnly`] owner.
#[derive(Clone)]
pub struct AddrIndex {
    /// The account xpub this index belongs to (identity of the wallet's keys).
    root: Xpub,
    /// `root/0` — the external (receive) chain.
    ext_chain: Xpub,
    /// `root/1` — the internal (change) chain.
    int_chain: Xpub,
    /// Hash160s of `ext_chain/{i}`, in index order.
    ext: Vec<Hash160>,
    /// Hash160s of `int_chain/{i}`, in index order.
    int: Vec<Hash160>,
    /// P6-X157: the compressed pubkeys of `ext_chain/{i}` (the 33 bytes
    /// [`Self::ext`] hashes), in index order — kept from the same
    /// derivation, so the scan filters get them without a second one.
    ext_pks: Vec<[u8; 33]>,
    /// P6-X157: the compressed pubkeys of `int_chain/{i}`, in index order.
    int_pks: Vec<[u8; 33]>,
    /// Every derived hash → (internal, index). The first chain to reach a
    /// hash wins (callers extend external first), mirroring the old
    /// from-scratch walk's match order.
    map: HashMap<Hash160, (bool, u32)>,
}

impl fmt::Debug for AddrIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Public data only (rule 8), but compact: the vectors can hold
        // thousands of hashes.
        f.debug_struct("AddrIndex")
            .field("root", &self.root.network)
            .field("external", &self.ext.len())
            .field("internal", &self.int.len())
            .finish()
    }
}

impl AddrIndex {
    /// Build the index for an account xpub: the two chain xpubs derived
    /// once; no per-address work until the first extension.
    ///
    /// # Errors
    ///
    /// [`KeyError::XKey`] if a chain step fails (a degenerate public key
    /// — probability ~2^-256; kept typed, never panicked).
    pub fn for_root(root: &Xpub) -> Result<Self, KeyError> {
        let secp = Secp256k1::new();
        Ok(Self {
            root: *root,
            ext_chain: root
                .ckd_pub(
                    &secp,
                    ChildNumber::from_normal_idx(0).map_err(KeyError::XKey)?,
                )
                .map_err(KeyError::XKey)?,
            int_chain: root
                .ckd_pub(
                    &secp,
                    ChildNumber::from_normal_idx(1).map_err(KeyError::XKey)?,
                )
                .map_err(KeyError::XKey)?,
            ext: Vec::new(),
            int: Vec::new(),
            ext_pks: Vec::new(),
            int_pks: Vec::new(),
            map: HashMap::new(),
        })
    }

    /// Extend one chain to cover `0..end` (a no-op when already covered).
    ///
    /// Each new index is ONE `ckd_pub` step from the stored chain xpub —
    /// the pre-P6-F016 path ran two steps plus a fresh verification
    /// context per address.
    ///
    /// # Errors
    ///
    /// [`KeyError::IndexLimit`] if `end` is past [`MAX_DERIVATION_INDEX`]
    /// (P6-X62: checked before any derivation, so a far index costs nothing
    /// and the index is left as it was). [`KeyError::XKey`] if a step
    /// produces a degenerate key (typed, never panicked).
    pub fn extend_to(&mut self, internal: bool, end: u32) -> Result<(), KeyError> {
        if end > MAX_DERIVATION_INDEX {
            return Err(KeyError::IndexLimit);
        }
        let secp = Secp256k1::new();
        let (chain, hashes, pks) = if internal {
            (&self.int_chain, &mut self.int, &mut self.int_pks)
        } else {
            (&self.ext_chain, &mut self.ext, &mut self.ext_pks)
        };
        let from = hashes.len() as u32;
        for i in from..end {
            // Same overflow guard the old `path()` had: `from_normal_idx`
            // rejects indices ≥ 2^31 instead of silently hardening them.
            let child = ChildNumber::from_normal_idx(i).map_err(KeyError::XKey)?;
            let pk = chain
                .ckd_pub(&secp, child)
                .map_err(KeyError::XKey)?
                .public_key;
            let ser = pk.serialize();
            let h = Hash160::from_stored(hash160(&ser));
            hashes.push(h);
            pks.push(ser);
            self.map.entry(h).or_insert((internal, i));
        }
        Ok(())
    }

    /// One map lookup: which `(internal, index)` derived this hash, if
    /// the index covers it. `mark_paid` was a derive-every-address loop;
    /// this is the single lookup it becomes.
    #[inline]
    pub fn lookup(&self, hash: &Hash160) -> Option<(bool, u32)> {
        self.map.get(hash).copied()
    }

    /// The chain's derived hashes in index order (as far as extended).
    #[inline]
    pub fn window_hashes(&self, internal: bool) -> &[Hash160] {
        if internal { &self.int } else { &self.ext }
    }

    /// P6-X157: the chain's derived compressed pubkeys, in the order of
    /// [`Self::window_hashes`] (entry `i` hashes to its entry `i`).
    #[inline]
    pub fn window_pubkeys(&self, internal: bool) -> &[[u8; 33]] {
        if internal {
            &self.int_pks
        } else {
            &self.ext_pks
        }
    }

    /// The P2PKH address string at `{chain}/{index}` — a base58 encode of
    /// an already-derived hash (no derivation, no context).
    ///
    /// # Errors
    ///
    /// [`KeyError::XKey`] if the index hasn't been extended past
    /// `index` (a caller bug, reported typed per AGENTS rule 5).
    pub fn address(&self, internal: bool, index: u32, params: &Params) -> Result<String, KeyError> {
        let h = (if internal { &self.int } else { &self.ext })
            .get(index as usize)
            .ok_or(KeyError::from(bitcoin::bip32::Error::InvalidChildNumber(
                index,
            )))?;
        Ok(Address::p2pkh(*h).display(params))
    }

    /// Total derived addresses across both chains.
    #[inline]
    pub fn len(&self) -> usize {
        self.ext.len() + self.int.len()
    }

    /// Whether neither chain has been extended yet.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A wallet that can derive and list addresses but never sign.
pub struct WatchOnly {
    /// The imported account-level xpub: `m/44'/{coin'}/{account'}`.
    root: Xpub,
    /// The BIP44 account this xpub encodes (account 0 = the default wallet).
    account: u32,
    /// P6-F016: the derived-address index (public data only — survives a
    /// vault lock with its owner). Built at import time; extended in
    /// place as the window grows. `address` routes through it so no
    /// caller re-derives from scratch.
    cache: RefCell<AddrIndex>,
}

impl fmt::Debug for WatchOnly {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Rule 8: public material only, compact (the cache can hold
        // thousands of hashes).
        f.debug_struct("WatchOnly")
            .field("root", &self.root.network)
            .field("account", &self.account)
            .field("addr_index", &self.cache.borrow().len())
            .finish()
    }
}

impl Clone for WatchOnly {
    fn clone(&self) -> Self {
        Self {
            root: self.root,
            account: self.account,
            // RefCell clones its contents — the public index, not secrets.
            cache: self.cache.clone(),
        }
    }
}

/// Value equality over the imported key only: the address index is
/// derived state (two wallets with the same xpub are the same wallet even
/// mid-growth), so it is excluded.
impl PartialEq for WatchOnly {
    fn eq(&self, other: &Self) -> bool {
        self.root == other.root && self.account == other.account
    }
}

impl Eq for WatchOnly {}

impl WatchOnly {
    /// Import an account-level extended public key.
    ///
    /// An account xpub sits exactly at `m/44'/<coin>'/<account>'` — depth
    /// 3 with a hardened account child. A master xpub (depth 0) or any
    /// other shape cannot seed the gap scan, so both are refused with an
    /// error that names the expected key (card P3-H10, Fable F2).
    ///
    /// # Errors
    ///
    /// [`KeyError::PrivateKey`] if the string is not a parseable extended
    /// public key, [`KeyError::VersionPrefix`] if its version bytes belong
    /// to a different chain than `params`, or if it is not an
    /// account-level key (its `want` field then carries the expected key).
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
        // Fable F2: require the account-level shape — depth 3 and a
        // hardened account child. A depth-0 master xpub carries
        // child_number = normal 0, so the depth and hardening checks are
        // each necessary on their own.
        if root.depth != 3 || !root.child_number.is_hardened() {
            let got = if root.depth != 3 {
                format!("xpub at depth {}", root.depth)
            } else {
                "xpub with a non-hardened account child".to_string()
            };
            return Err(KeyError::VersionPrefix {
                chain: params.chain.name().to_string(),
                got,
                want: format!(
                    "the account xpub (m/44'/{coin}'/{account}'), as `rl-cli xpub` prints",
                    coin = params.bip44_coin_type
                ),
            });
        }
        Ok(Self {
            root,
            account,
            // P6-F016: build the index now (two chain xpubs — public
            // material only); per-address work starts on first use.
            cache: RefCell::new(AddrIndex::for_root(&root)?),
        })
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
    ///
    /// P6-F016: extends the shared derived-address index one step (a
    /// no-op when already covered) and base58-encodes — the pre-P6-F016
    /// path built a fresh verification context and ran two derivation
    /// steps on every call.
    #[inline]
    pub fn address(&self, internal: bool, index: u32, params: &Params) -> Result<String, KeyError> {
        let mut idx = self.cache.borrow_mut();
        idx.extend_to(internal, index.saturating_add(1))?;
        idx.address(internal, index, params)
    }

    /// P6-F016: extend the shared index so `0..end` is covered on one
    /// chain (a no-op when already covered). Call with the gap window's
    /// end before reading [`Self::window_hashes`].
    ///
    /// # Errors
    ///
    /// [`KeyError::IndexLimit`] if `end` is past [`MAX_DERIVATION_INDEX`]
    /// (P6-X62); [`KeyError::XKey`] if a derivation step fails (typed,
    /// never panicked).
    pub fn extend_window(&self, internal: bool, end: u32) -> Result<(), KeyError> {
        self.cache.borrow_mut().extend_to(internal, end)
    }

    /// P6-F016: the chain's derived hash160s in index order (as far as
    /// extended). `watch_set` reads these instead of deriving, base58
    /// round-tripping and quadratic de-duplicating per address.
    pub fn window_hashes(&self, internal: bool) -> Vec<Hash160> {
        self.cache.borrow().window_hashes(internal).to_vec()
    }

    /// P6-X157: the chain's derived compressed pubkeys in index order, the
    /// keys [`Self::window_hashes`] hashes (same length, same order), kept
    /// from the index's one derivation. `watch_set` puts them in the scan
    /// filters, so a spend matches by its scriptSig's pubkey.
    pub fn window_pubkeys(&self, internal: bool) -> Vec<[u8; 33]> {
        self.cache.borrow().window_pubkeys(internal).to_vec()
    }

    /// P6-F016: which `(internal, index)` this hash belongs to, if the
    /// shared index covers it — the one lookup `mark_paid` becomes.
    #[inline]
    pub fn lookup(&self, hash: &Hash160) -> Option<(bool, u32)> {
        self.cache.borrow().lookup(hash)
    }

    /// P6-V41a (finding 057 item 1): how far the shared index reaches —
    /// `(external len, internal len, first external hash)`. The watch set
    /// lists every derived hash as far as extended
    /// ([`Self::window_hashes`]), so this triple moves whenever the derived
    /// part of the watch set can: a window extension (the gap grew, or an
    /// `address` call reached past it) grows a length, and a different
    /// xpub changes the first hash. The sync driver's watch-set cache keys
    /// on it instead of cloning both chains' vectors per batch.
    pub fn index_extent(&self) -> (usize, usize, Option<Hash160>) {
        let idx = self.cache.borrow();
        let ext = idx.window_hashes(false);
        (
            ext.len(),
            idx.window_hashes(true).len(),
            ext.first().copied(),
        )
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

    /// Fable F2: a master (depth-0) xpub cannot seed the gap scan —
    /// refused, and the error names the key to pass instead.
    #[test]
    fn master_xpub_refused_names_expected_key() {
        let kc = keychain_mainnet();
        let master = kc.xprv();
        let master_xpub = bitcoin::bip32::Xpub::from_priv(&secp256k1::Secp256k1::new(), &master);
        let msg = WatchOnly::from_xpub(&master_xpub.to_string(), 0, &MAINNET)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("depth 0"), "got: {msg}");
        assert!(
            msg.contains("the account xpub (m/44'/200'/0')"),
            "error must name the expected key, got: {msg}"
        );
        assert!(
            msg.contains("as `rl-cli xpub` prints"),
            "error must cite where the key comes from, got: {msg}"
        );
    }

    /// Fable F2: an xpub at depth 3 whose account child is NOT hardened
    /// (`m/44'/200'/0` without the `'`) is also not the account xpub.
    #[test]
    fn non_hardened_account_child_refused() {
        let kc = keychain_mainnet();
        let secp = secp256k1::Secp256k1::new();
        let nums = [
            ChildNumber::from_hardened_idx(44).unwrap(),
            ChildNumber::from_hardened_idx(200).unwrap(),
            ChildNumber::from_normal_idx(0).unwrap(),
        ];
        let path = DerivationPath::from(nums.as_slice());
        let acc = kc.xprv().derive_priv(&secp, &path).unwrap();
        let xpub = bitcoin::bip32::Xpub::from_priv(&secp, &acc);
        let msg = WatchOnly::from_xpub(&xpub.to_string(), 0, &MAINNET)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("non-hardened"), "got: {msg}");
        assert!(
            msg.contains("the account xpub (m/44'/200'/0')"),
            "got: {msg}"
        );
    }

    // ------------------------------------------------------------------
    // P6-F016 (Fable finding 016): the derived-address index
    // ------------------------------------------------------------------

    /// The pre-P6-F016 derivation path: a fresh verification context, two
    /// steps from the account xpub, then the hash160.
    fn scratch_hash(wo: &WatchOnly, internal: bool, i: u32) -> Hash160 {
        let pk = wo
            .derive_pub_key(internal, i)
            .expect("scratch derive")
            .public_key;
        Hash160::from_stored(hash160(&pk.serialize()))
    }

    /// The card's 500-address wallet (both windows 0..250, i.e. max_used
    /// 200 + gap 50 on each chain): the index equals a from-scratch
    /// derivation at every index, in window order, with one lookup
    /// resolving back to the same (chain, index).
    #[test]
    fn p6_f016_index_matches_scratch_for_500_address_wallet() {
        let kc = keychain_mainnet();
        let wo = WatchOnly::from_xpub(
            &kc.xpub_for_account(0).expect("xpub").to_string(),
            0,
            &MAINNET,
        )
        .expect("import");
        wo.extend_window(false, 250).expect("extend external");
        wo.extend_window(true, 250).expect("extend internal");
        for internal in [false, true] {
            let hs = wo.window_hashes(internal);
            assert_eq!(hs.len(), 250, "chain {internal} window");
            for i in 0..250u32 {
                let want = scratch_hash(&wo, internal, i);
                assert_eq!(hs[i as usize], want, "chain {internal} index {i}");
                assert_eq!(
                    wo.address(internal, i, &MAINNET).expect("addr"),
                    Address::p2pkh(want).display(&MAINNET),
                    "chain {internal} index {i}"
                );
                assert_eq!(
                    wo.lookup(&want),
                    Some((internal, i)),
                    "lookup chain {internal} index {i}"
                );
            }
        }
    }

    /// The finding's property test: random (non-monotone) window-growth
    /// sequences — after every extension the cached vectors still equal
    /// a from-scratch derivation and every hash looks up to its own
    /// (chain, index).
    #[cfg(test)]
    mod prop {
        use super::*;

        proptest::proptest! {
            #[test]
            fn p6_f016_random_growth_sequences_stay_equal(
                steps in proptest::collection::vec((0..60u32, 0..60u32), 1..16),
            ) {
                let kc = keychain_mainnet();
                let wo = WatchOnly::from_xpub(
                    &kc.xpub_for_account(0).expect("xpub").to_string(),
                    0,
                    &MAINNET,
                )
                .expect("import");
                // Running maxima turn the raw pairs into a valid growth
                // sequence (gap windows only ever grow). Each newly covered
                // index must equal the from-scratch derivation and look up
                // to its own (chain, index).
                let mut ext_end = 0u32;
                let mut int_end = 0u32;
                let mut ext_done = 0u32;
                let mut int_done = 0u32;
                for (e, i) in steps {
                    ext_end = ext_end.max(e);
                    int_end = int_end.max(i);
                    wo.extend_window(false, ext_end).expect("extend external");
                    wo.extend_window(true, int_end).expect("extend internal");
                    let he = wo.window_hashes(false);
                    let hi = wo.window_hashes(true);
                    assert_eq!(he.len(), ext_end as usize, "external coverage");
                    assert_eq!(hi.len(), int_end as usize, "internal coverage");
                    for idx in ext_done..ext_end {
                        assert_eq!(
                            he[idx as usize],
                            scratch_hash(&wo, false, idx),
                            "external {idx}"
                        );
                        assert_eq!(wo.lookup(&he[idx as usize]), Some((false, idx)), "ext lookup {idx}");
                    }
                    for idx in int_done..int_end {
                        assert_eq!(
                            hi[idx as usize],
                            scratch_hash(&wo, true, idx),
                            "internal {idx}"
                        );
                        assert_eq!(wo.lookup(&hi[idx as usize]), Some((true, idx)), "int lookup {idx}");
                    }
                    ext_done = ext_end;
                    int_done = int_end;
                }
            }
        }
    }

    /// The card's timed test (recorded, not enforced): building the watch
    /// set for 2 × 1,050 addresses — the pre-P6-F016 from-scratch cost
    /// versus the shared index build + read, plus the warm mark_paid
    /// lookup the index becomes.
    #[test]
    fn p6_f016_watch_set_1000_addresses_timed() {
        const END: u32 = 1050;
        let kc = keychain_mainnet();
        let wo = WatchOnly::from_xpub(
            &kc.xpub_for_account(0).expect("xpub").to_string(),
            0,
            &MAINNET,
        )
        .expect("import");

        // BEFORE: the old watch_set body — every address derived from
        // scratch (fresh context + two steps each).
        let t0 = std::time::Instant::now();
        let mut scratch = Vec::with_capacity(2 * END as usize);
        for internal in [false, true] {
            for i in 0..END {
                scratch.push(scratch_hash(&wo, internal, i));
            }
        }
        let before = t0.elapsed();

        // AFTER: one shared index, extended in place; watch_set reads the
        // vectors, mark_paid is one lookup.
        let t1 = std::time::Instant::now();
        wo.extend_window(false, END).expect("extend external");
        wo.extend_window(true, END).expect("extend internal");
        let watch: Vec<Hash160> = wo
            .window_hashes(false)
            .into_iter()
            .chain(wo.window_hashes(true))
            .collect();
        let warm_read = || {
            let h = wo.window_hashes(false);
            wo.window_hashes(true).len() + h.len()
        };
        warm_read();
        let after = t1.elapsed();

        // Steady state: the window hasn't grown, so the next watch_set is
        // two no-op extends + vector reads (the pre-P6-F016 path re-ran
        // the whole from-scratch loop here).
        let t3 = std::time::Instant::now();
        for _ in 0..100 {
            wo.extend_window(false, END).expect("no-op extend");
            wo.extend_window(true, END).expect("no-op extend");
            warm_read();
        }
        let warm = t3.elapsed();

        let target = watch[END as usize + (END - 1) as usize]; // deepest internal hash
        let hit = wo.lookup(&target);
        assert_eq!(hit, Some((true, END - 1)), "mark_paid lookup");
        assert_eq!(watch, scratch, "index must equal from-scratch derivation");

        // Warm lookup cost (the mark_paid hot path) — recorded only.
        let t2 = std::time::Instant::now();
        for _ in 0..10_000 {
            assert_eq!(wo.lookup(&target), Some((true, END - 1)));
        }
        let lookups = t2.elapsed();

        eprintln!(
            "P6-F016 timing @ {END} addresses/chain: from-scratch {before:?} \
             → indexed build+read {after:?}; 100 warm watch reads {warm:?} \
             (~{:.3}/read); 10k mark_paid lookups {lookups:?} (~{:.2}/lookup)",
            warm.as_secs_f64() * 1000.0,
            lookups.as_secs_f64() * 1_000_000.0 / 10_000.0
        );
    }

    /// P6-X62 (X17-R item 8): an index past [`MAX_DERIVATION_INDEX`] is a
    /// typed refusal before any derivation, and the index is left as it
    /// was. Before the cap `extend_window` derived (and kept) every address
    /// up to the asked end: minutes, then out of memory, for a far one.
    #[test]
    fn an_index_past_the_cap_is_refused_at_once() {
        let kc = keychain_mainnet();
        let wo = WatchOnly::from_xpub(
            &kc.xpub_for_account(0).expect("xpub").to_string(),
            0,
            &Params::MAINNET,
        )
        .expect("import");
        wo.extend_window(false, 5).expect("a real window extends");
        let before = wo.index_extent();
        let t = std::time::Instant::now();
        for end in [MAX_DERIVATION_INDEX + 1, 5_000_000, u32::MAX] {
            for internal in [false, true] {
                assert_eq!(
                    wo.extend_window(internal, end),
                    Err(KeyError::IndexLimit),
                    "end {end}, internal {internal}"
                );
            }
        }
        // One address past the cap goes the same way (`address` extends to
        // `index + 1` first).
        assert_eq!(
            wo.address(false, MAX_DERIVATION_INDEX, &Params::MAINNET),
            Err(KeyError::IndexLimit)
        );
        assert_eq!(wo.index_extent(), before, "nothing derived");
        assert!(
            t.elapsed() < std::time::Duration::from_secs(1),
            "refused at once, took {:?}",
            t.elapsed()
        );
        // Below the cap nothing changed: the same address as the keychain.
        assert_eq!(
            wo.address(false, 4, &Params::MAINNET).expect("index 4"),
            kc.address(0, false, 4, &Params::MAINNET)
                .expect("keychain 4")
        );
    }

    /// P6-X157: the index keeps each derived pubkey beside its hash — the
    /// same 33 bytes a from-scratch derivation gives, hashing to the hash
    /// at the same position — and keeps them in step as the window grows.
    #[test]
    fn x157_window_pubkeys_are_the_keys_the_hashes_hash() {
        let kc = keychain_mainnet();
        let wo = WatchOnly::from_xpub(
            &kc.xpub_for_account(0).expect("xpub").to_string(),
            0,
            &MAINNET,
        )
        .expect("import");
        for end in [5u32, 30] {
            for internal in [false, true] {
                wo.extend_window(internal, end).expect("extend");
                let hs = wo.window_hashes(internal);
                let pks = wo.window_pubkeys(internal);
                assert_eq!(pks.len(), hs.len(), "chain {internal} to {end}");
                for (i, (pk, h)) in pks.iter().zip(&hs).enumerate() {
                    assert_eq!(Hash160::from_stored(hash160(pk)), *h, "index {i}");
                    let want = wo
                        .derive_pub_key(internal, i as u32)
                        .expect("scratch derive")
                        .public_key
                        .serialize();
                    assert_eq!(*pk, want, "chain {internal} index {i}");
                }
            }
        }
    }
}
