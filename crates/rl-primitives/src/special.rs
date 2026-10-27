//! Special transaction payloads (decode-only families) per spec 04 types 1–6.
//!
//! ProTx types 1–4 (ProReg/ProUpServ/ProUpReg/ProUpRev) and the quorum
//! commitment (type 6) are *decode only* for the wallet: displayed, matched
//! by bloom on their fields, never built. This module freezes the envelope
//! shapes; P1-A2 implements the field-level decoding (CbTx v2 and the
//! commitment also live here in spirit — the coinbase payload struct itself
//! is [`crate::tx::CoinbaseV2`]).

use crate::encoding::{Decodable, DecodeError, Decoder, Encodable, Encoder};
use crate::hash::Hash256;

/// An opaque special-transaction payload with its type byte, for the
/// decode-only families (spec 04 types 1–4, 6).
///
/// P1-A2 replaces the opaque `payload` with the decoded field structs
/// (`ProUpServ`, `CFinalCommitment`, …); until then the wallet can store,
/// hash and display the raw bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProTxPayload {
    /// The `nType` byte (1–4 or 6).
    pub tx_type: u8,
    /// The raw type-specific bytes (after the int32 version framing).
    pub payload: Vec<u8>,
}

impl ProTxPayload {
    /// Parse a type-specific payload from raw bytes.
    /// Frozen shape; P1-A2 implements.
    pub fn parse(_tx_type: u8, _payload: &[u8]) -> Result<Self, DecodeError> {
        unimplemented!()
    }
}

impl Encodable for ProTxPayload {
    /// Wire layout: the type payload as-is (framing belongs to
    /// [`crate::tx::RawTx`]).
    fn encode(&self, _e: &mut Encoder) -> Result<(), crate::encoding::EncodeError> {
        unimplemented!()
    }
}

impl Decodable for ProTxPayload {
    fn decode(_d: &mut Decoder) -> Result<Self, DecodeError> {
        unimplemented!()
    }
}

/// A quorum commitment (type 6, `CFinalCommitment`) — decode only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuorumCommitment {
    /// The raw commitment bytes (P1-A2 decodes the fields: quorum height,
    /// members, public keys, ChainLock sig).
    pub raw: Vec<u8>,
}

impl QuorumCommitment {
    /// The commitment's hash (used in the coinbase v2 quorum merkle root).
    /// Frozen shape; P1-A2 implements.
    pub fn hash(&self) -> Hash256 {
        unimplemented!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protx_envelope_carries_type_and_bytes() {
        let p = ProTxPayload {
            tx_type: 2,
            payload: vec![0xDE, 0xAD],
        };
        assert_eq!(p.tx_type, 2);
        assert_eq!(p.payload.len(), 2);
        assert_eq!(p, p.clone());
    }

    #[test]
    fn commitment_shape_holds_raw_bytes() {
        let c = QuorumCommitment {
            raw: vec![1, 2, 3, 4],
        };
        assert_eq!(c.raw, vec![1, 2, 3, 4]);
    }
}
