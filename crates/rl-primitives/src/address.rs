//! Addresses, WIF private keys and the payment-URI shape per spec
//! 13-hd-wallets (prefixes live in [`crate::network::AddressPrefix`]).
//!
//! An address is either base58Check (P2PKH / P2SH) or bech32 (witness
//! program). Encoding/decoding needs the chain's prefixes, so every
//! serializing API takes a [`crate::network::Params`]. WIF layout:
//! `wif prefix (1) ‖ key (32) ‖ [0x01 compressed] ‖ checksum (4)`.
//! P1-B2 implements the behaviour; this file freezes the shapes.

use crate::encoding::DecodeError;
use crate::hash::Hash160;
use crate::network::Params;

/// A spendable address in one of its three families (spec 13).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Address {
    /// Pay-to-public-key-hash (base58Check, prefix 84 mainnet / 111 regtest).
    P2pkh(Hash160),
    /// Pay-to-script-hash (base58Check, prefix 122 mainnet / 196 regtest).
    P2sh(Hash160),
    /// Bech32 witness program (HRP `rtm` mainnet / `bcrt` regtest).
    Bech32 {
        /// The human-readable part (from the chain's [`crate::network::AddressPrefix::bech32`]).
        hrp: String,
        /// The witness program bytes (length encodes the key kind).
        program: Vec<u8>,
    },
}

impl Address {
    /// Build a P2PKH address from a 160-bit key hash.
    pub fn p2pkh(hash: Hash160) -> Self {
        Address::P2pkh(hash)
    }

    /// Build a P2SH address from a 160-bit script hash.
    pub fn p2sh(hash: Hash160) -> Self {
        Address::P2sh(hash)
    }

    /// Encode to the network's string form (base58Check or bech32).
    /// Frozen shape; P1-B2 implements.
    pub fn display(&self, _params: &Params) -> String {
        unimplemented!()
    }

    /// Parse a network address string (rejects wrong prefixes for `params`).
    /// Frozen shape; P1-B2 implements.
    pub fn parse(_s: &str, _params: &Params) -> Result<Self, DecodeError> {
        unimplemented!()
    }
}

/// Encode a private key to WIF for `params` (`compressed` appends the 0x01
/// flag byte). Frozen shape; P1-B2 implements.
pub fn wif_encode(_key: &[u8], _compressed: bool, _params: &Params) -> String {
    unimplemented!()
}

/// Parse a WIF private key for `params`; returns the raw key bytes and the
/// compression flag. Rejects wrong prefix and bad checksum.
/// Frozen shape; P1-B2 implements.
pub fn wif_parse(_s: &str, _params: &Params) -> Result<(Vec<u8>, bool), DecodeError> {
    unimplemented!()
}

/// A `raptoreum:` payment URI (BIP-21-style query; spec 13).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaymentUri {
    /// The destination address string.
    pub address: String,
    /// Optional `amount` query value (in RTM, not satoshi).
    pub amount: Option<String>,
    /// Optional `label` query value.
    pub label: Option<String>,
    /// Optional `message` query value.
    pub message: Option<String>,
}

impl PaymentUri {
    /// Render the URI (`raptoreum:<address>?amount=…&label=…&message=…`).
    /// Frozen shape; P1-B2 implements.
    pub fn render(&self) -> String {
        unimplemented!()
    }

    /// Parse and validate a `raptoreum:` URI. Frozen shape; P1-B2 implements.
    pub fn parse(_s: &str) -> Result<Self, DecodeError> {
        unimplemented!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_constructors_hold_hashes() {
        let h = Hash160::ZERO;
        assert_eq!(Address::p2pkh(h), Address::P2pkh(h));
        assert_eq!(Address::p2sh(h), Address::P2sh(h));
        assert_eq!(
            Address::Bech32 {
                hrp: "rtm".into(),
                program: vec![0, 1]
            },
            Address::Bech32 {
                hrp: "rtm".into(),
                program: vec![0, 1]
            }
        );
    }

    #[test]
    fn uri_shape_carries_bip21_fields() {
        let u = PaymentUri {
            address: "R…".into(),
            amount: Some("0.5".into()),
            label: None,
            message: Some("coffee".into()),
        };
        assert_eq!(u.amount.as_deref(), Some("0.5"));
        assert_eq!(u.message.as_deref(), Some("coffee"));
    }
}
