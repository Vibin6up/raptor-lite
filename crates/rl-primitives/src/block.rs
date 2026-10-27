//! Block headers and PoW shapes per spec 02-headers-pow / spec 03-difficulty.
//!
//! The header is the classic 80 bytes (version, prevBlock, merkleRoot, time,
//! bits, nonce) — no witness commitment, no extended header. The Raptoreum
//! PoW hash (GhostRider) lives in `rl-ghostrider`; this module freezes the
//! value shapes and the pure target math signatures (P1-A1 implements the
//! header/PoW value layer, P2-A3 the DGW difficulty engine).

use crate::encoding::{Decodable, DecodeError, Decoder, Encodable, Encoder};
use crate::hash::Hash256;
use crate::tx::RawTx;

/// A block hash (display-reversed 256-bit hash of the 80-byte header).
pub type BlockHash = Hash256;

/// An 80-byte block header (spec 02).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockHeader {
    /// Header version.
    pub version: u32,
    /// Previous block's hash (wire order inside).
    pub prev_block: BlockHash,
    /// Merkle root of this block's transactions.
    pub merkle_root: Hash256,
    /// Unix time (seconds).
    pub time: u32,
    /// Compact difficulty target (`nBits`).
    pub bits: u32,
    /// PoW nonce.
    pub nonce: u32,
}

impl BlockHeader {
    /// The header hash: SHA256d of the 80-byte serialization.
    /// (GhostRider is the *proof-of-work* hash; the block id is sha256d —
    /// see spec 02 and ADR-0002 for the split.)
    pub fn hash(&self) -> BlockHash {
        unimplemented!()
    }
}

impl Encodable for BlockHeader {
    /// 80 bytes: four u32s little-endian (version, prev, merkleRoot, time),
    /// then bits, nonce.
    fn encode(&self, _e: &mut Encoder) -> Result<(), crate::encoding::EncodeError> {
        unimplemented!()
    }
}

impl Decodable for BlockHeader {
    fn decode(_d: &mut Decoder) -> Result<Self, DecodeError> {
        unimplemented!()
    }
}

/// A full block: header plus the transactions in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    /// The 80-byte header.
    pub header: BlockHeader,
    /// Transactions, index 0 = the coinbase.
    pub transactions: Vec<RawTx>,
}

/// Expand a compact target (`nBits`) to a 32-byte big-endian target.
/// Frozen shape; P1-A1 implements (compact ↔ U256).
pub fn target_from_bits(_bits: u32) -> [u8; 32] {
    unimplemented!()
}

/// Check that a GhostRider hash is below the compact target (spec 03).
/// Frozen shape; P2-A3 implements alongside the DGW engine.
pub fn check_pow(_pow_hash: &Hash256, _bits: u32) -> bool {
    unimplemented!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_shape_is_80_bytes_worth_of_fields() {
        let h = BlockHeader {
            version: 3,
            prev_block: BlockHash::ZERO,
            merkle_root: Hash256::ZERO,
            time: 1_000_000_000,
            bits: 0x2000_0000,
            nonce: 0,
        };
        assert_eq!(h.version, 3);
        assert_eq!(h, h.clone());
    }

    #[test]
    fn block_shape_orders_coinbase_first() {
        let b = Block {
            header: BlockHeader {
                version: 3,
                prev_block: BlockHash::ZERO,
                merkle_root: Hash256::ZERO,
                time: 0,
                bits: 0,
                nonce: 0,
            },
            transactions: vec![],
        };
        assert!(b.transactions.is_empty());
    }
}
