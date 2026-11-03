//! Partial merkle tree codec, bytes-only.
//!
//! Core `CPartialMerkleTree` wire layout (`raptoreum-src/src/merkleblock.h:90`):
//!
//! ```text
//! u32 totalTransactions | cs hashCount | 32-byte hash * | cs flagLen | flag bytes
//! ```
//!
//! This codec stores the components exactly as they appear on the wire so
//! `encode(decode(raw)) == raw` byte-identically. No tree traversal or
//! validation happens here; that belongs to the primitives layer (A1
//! `PartialMerkleTree` semantics) once it lands on main.

use rl_primitives::encoding::{Decodable, DecodeError, Decoder, Encodable, EncodeError, Encoder};
use rl_primitives::hash::Hash256;

use crate::cs::{read_compact_size, write_compact_size};
use crate::mn::bounded_capacity;

/// Upper bound on hashes in a single PMT. Far above any real block; bounds
/// memory against a hostile peer.
const MAX_PMT_HASHES: u64 = 1 << 20;

/// A partial merkle tree stored as its exact wire components.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartialMerkleTree {
    /// `nTransactions`: number of transactions the tree describes.
    pub total_transactions: u32,
    /// Hashes in tree-traversal order, stored byte order.
    pub hashes: Vec<Hash256>,
    /// Node flag bytes, verbatim from the wire (padding bits included).
    pub node_flags: Vec<u8>,
}

impl PartialMerkleTree {
    /// Number of flag bits carried (`node_flags.len() * 8`).
    pub fn flag_bits(&self) -> usize {
        self.node_flags.len() * 8
    }
}

impl Encodable for PartialMerkleTree {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.u32(self.total_transactions);
        write_compact_size(e, self.hashes.len() as u64)?;
        for h in &self.hashes {
            for &b in h.as_bytes() {
                e.u8(b);
            }
        }
        write_compact_size(e, self.node_flags.len() as u64)?;
        for &b in &self.node_flags {
            e.u8(b);
        }
        Ok(())
    }
}

impl Decodable for PartialMerkleTree {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let total_transactions = d.u32()?;
        let n_hashes = read_compact_size(d)?;
        if n_hashes > MAX_PMT_HASHES {
            return Err(DecodeError::Invalid(format!(
                "PMT with {n_hashes} hashes exceeds the {MAX_PMT_HASHES} bound"
            )));
        }
        // F21: bound by the frame (32-byte hashes).
        let mut hashes = Vec::with_capacity(bounded_capacity(n_hashes, d.remaining(), 32));
        for _ in 0..n_hashes {
            hashes.push(Hash256::from_stored(d.fixed::<32>()?));
        }
        let n_flag_bytes = read_compact_size(d)?;
        if n_flag_bytes > MAX_PMT_HASHES.div_ceil(8) {
            return Err(DecodeError::Invalid(format!(
                "PMT with {n_flag_bytes} flag bytes exceeds the bound"
            )));
        }
        // F21: bound by the frame (flag bytes are 1 byte each).
        let mut node_flags = Vec::with_capacity(bounded_capacity(n_flag_bytes, d.remaining(), 1));
        for _ in 0..n_flag_bytes {
            node_flags.push(d.u8()?);
        }
        // One flag bit per hash at minimum (padding bits may follow).
        if n_flag_bytes * 8 < n_hashes {
            return Err(DecodeError::Invalid(format!(
                "PMT flag bytes ({n_flag_bytes}) cover fewer bits than its {n_hashes} hashes"
            )));
        }
        Ok(Self {
            total_transactions,
            hashes,
            node_flags,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> PartialMerkleTree {
        PartialMerkleTree {
            total_transactions: 4,
            hashes: vec![Hash256::ZERO; 2],
            node_flags: vec![0b01, 0b01],
        }
    }

    /// The empty tree encodes as `u32 0 | cs 0 | cs 0` — six zero bytes.
    #[test]
    fn empty_round_trips() {
        let pmt = PartialMerkleTree {
            total_transactions: 0,
            hashes: Vec::new(),
            node_flags: Vec::new(),
        };
        let mut e = Encoder::new();
        pmt.encode(&mut e).unwrap();
        let wire = e.finish();
        assert_eq!(wire, [0u8, 0, 0, 0, 0, 0]);
        let back = PartialMerkleTree::decode(&mut Decoder::new(&wire)).unwrap();
        assert_eq!(back, pmt);
    }

    /// `decode(encode(x)) == x` and `encode(decode(raw)) == raw`, byte-identical.
    #[test]
    fn round_trip_is_byte_identical() {
        let pmt = sample();
        let mut e = Encoder::new();
        pmt.encode(&mut e).unwrap();
        let wire = e.finish();
        // 4 (u32 LE) + 1 (cs = 2) + 64 (2 hashes) + 1 (cs = 2) + 2 (flags).
        assert_eq!(wire.len(), 72);
        let back = PartialMerkleTree::decode(&mut Decoder::new(&wire)).unwrap();
        assert_eq!(back, pmt);
        assert_eq!(back.flag_bits(), 16);
        let mut e2 = Encoder::new();
        back.encode(&mut e2).unwrap();
        assert_eq!(e2.finish(), wire);
    }

    /// Flag bytes that cannot carry one bit per hash are rejected.
    #[test]
    fn short_flag_coverage_rejected() {
        let bad = PartialMerkleTree {
            total_transactions: 1,
            hashes: vec![Hash256::ZERO; 2],
            node_flags: Vec::new(),
        };
        let mut e = Encoder::new();
        bad.encode(&mut e).unwrap();
        let wire = e.finish();
        let err = match PartialMerkleTree::decode(&mut Decoder::new(&wire)) {
            Ok(_) => panic!("decode must reject the short flag coverage"),
            Err(e) => e,
        };
        assert!(matches!(err, DecodeError::Invalid(_)));
    }
}
