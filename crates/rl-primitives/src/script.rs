//! Scripts: the raw `scriptPubKey`/`scriptSig` bytes plus classification
//! predicates per spec 04 (policy ops) and spec 06 (asset transfer suffix).
//!
//! The value type is the raw bytes — everything else (opcodes, DIP0020,
//! asset-suffix detection) is behaviour that P1-B2 implements. The frozen
//! contract is: what the predicates return and what `asset_transfer` yields
//! (`CAssetTransfer`, spec 06).

use crate::encoding::DecodeError;
use crate::tx::AssetTransfer;

/// A script (raw op-bytes) — `scriptPubKey` or `scriptSig` content.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Script(Vec<u8>);

impl Script {
    /// Wrap already-parsed script bytes.
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// The empty script.
    pub const fn empty() -> Self {
        Self(vec![])
    }

    /// The raw script bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Byte length of the script.
    pub const fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the script has no bytes.
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// P2PKH: `OP_DUP OP_HASH160 <20 bytes> OP_EQUAL OP_EQUALHASH` (25 bytes).
    /// Frozen shape; P1-B2 implements.
    pub fn is_p2pkh(&self) -> bool {
        unimplemented!()
    }

    /// P2SH: `OP_HASH160 <20 bytes> OP_EQUAL` (23 bytes).
    /// Frozen shape; P1-B2 implements.
    pub fn is_p2sh(&self) -> bool {
        unimplemented!()
    }

    /// A witness-program-shaped script (bech32 address backing).
    /// Frozen shape; P1-B2 implements.
    pub fn is_witness_program(&self) -> bool {
        unimplemented!()
    }

    /// `CScript::IsAssetScript` exactly (spec 06): size > 31, byte\[25\] ==
    /// `0xbc` (OP_ASSET_ID), `rtm` marker at index 27 (short push) or 28
    /// (`size >= 105`, PUSHDATA1). Frozen shape; P1-B2 implements.
    pub fn is_asset_script(&self) -> bool {
        unimplemented!()
    }

    /// Parse the trailing `CAssetTransfer` out of an asset transfer script
    /// (the 25-byte P2PKH prefix carries the payee; this is the metadata
    /// after it). Returns an error for scripts that are not asset scripts.
    /// Frozen shape; P1-B2 implements.
    pub fn asset_transfer(&self) -> Result<AssetTransfer, DecodeError> {
        unimplemented!()
    }
}

impl From<Vec<u8>> for Script {
    /// Wrap owned bytes.
    fn from(bytes: Vec<u8>) -> Self {
        Self::new(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_constructors_and_accessors() {
        let s = Script::new(vec![0x76, 0xA9, 0x14, 0x00, 0x71]);
        assert_eq!(s.as_bytes(), &[0x76, 0xA9, 0x14, 0x00, 0x71]);
        assert_eq!(s.len(), 5);
        assert!(!s.is_empty());
        assert!(Script::empty().is_empty());

        let from_vec: Script = vec![1, 2].into();
        assert_eq!(from_vec.as_bytes(), &[1, 2]);
    }
}
