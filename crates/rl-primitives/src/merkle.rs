//! Merkle trees and partial merkle trees (PMTs) per spec 02 / PLAN §5.1.
//!
//! Every 32-byte hash in this module is a [`Hash256`] in wire order; PMT
//! verification recomputes the header merkle root and compares byte-for-byte
//! (raw-byte order, spec 09 note). P1-A1 implements the behaviour; this file
//! freezes the shapes.

use crate::encoding::{Decodable, DecodeError, Decoder, Encodable, Encoder};
use crate::hash::Hash256;

/// The merkle root of a set of txids (Bitcoin pairing rule: odd last element
/// duplicated). Frozen shape; P1-A1 implements.
pub fn merkle_root(_hashes: &[Hash256]) -> Hash256 {
    unimplemented!()
}

/// A partial merkle tree proof (PLAN §5.1: PMT → header merkle root).
///
/// Each node pairs a sibling hash with a flag: `true` = the sibling sits on
/// the **right** of the level-join, `false` = on the left.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MerkleProof {
    /// The leaf txid being proven.
    pub leaf: Hash256,
    /// Sibling nodes bottom-up, with side flags.
    pub nodes: Vec<(Hash256, bool)>,
}

impl MerkleProof {
    /// Recompute the root from the leaf and siblings, and check it equals
    /// `root`. Frozen shape; P1-A1 implements.
    pub fn verify(&self, _root: &Hash256) -> bool {
        unimplemented!()
    }
}

impl Encodable for MerkleProof {
    /// Wire layout (merkleblock payload, spec 10): leaf, then one entry per
    /// node (32 bytes + 1 flag byte).
    fn encode(&self, _e: &mut Encoder) -> Result<(), crate::encoding::EncodeError> {
        unimplemented!()
    }
}

impl Decodable for MerkleProof {
    fn decode(_d: &mut Decoder) -> Result<Self, DecodeError> {
        unimplemented!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proof_shape_roundtrips_as_data() {
        let p = MerkleProof {
            leaf: Hash256::ZERO,
            nodes: vec![(Hash256::ZERO, true), (Hash256::ZERO, false)],
        };
        assert_eq!(p.nodes.len(), 2);
        assert_eq!(p, p.clone());
    }
}
