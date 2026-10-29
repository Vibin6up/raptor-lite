//! Embedded mainnet checkpoint table (spec 15 / PLAN §5.13).
//!
//! Every 10,000 blocks a checkpoint carries (height, hash, nBits, time,
//! cumulative chain work) plus the **Merkle root over the 10,000-block
//! header window** ending at that height — [`header_window_root`] of the ids
//! `[max(0, h - 9999) ..= h]`, consumed by P3's Electrum checkpoint proofs
//! (§5.11 / PLAN 650).
//!
//! Values were captured from the Raptoreum Core node (develop@458a069) and
//! cross-checked against `test-vectors/headers/checkpoint_*.json`: hash /
//! nBits / time straight from the vector files; chain work and the window
//! Merkle roots node-captured (fetch script kept in the P2-A2 scratch
//! directory). Hash and Merkle-root byte arrays are **stored (wire) order** —
//! the same byte order as the `hash` fields in the vector files, hence
//! [`Hash256::from_stored`].

use rl_primitives::hash::Hash256;
use rl_primitives::merkle::merkle_root;

use crate::store::error::{StoreError, U256};

/// One checkpoint row — also the shape persisted in `chain.sqlite`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Checkpoint {
    pub height: u64,
    /// Block hash, stored (wire) byte order.
    pub hash: Hash256,
    /// Difficulty at this height.
    pub nbits: u32,
    /// Block timestamp (unix).
    pub time: u32,
    /// Cumulative chain work up to and including this height.
    pub chainwork: U256,
    /// Merkle root over the 10,000-block header window ending here.
    pub merkle_root: Hash256,
}

/// Window size in blocks for the checkpoint Merkle root (PLAN §5.13).
pub const WINDOW: u64 = 10_000;

/// Mainnet genesis anchor: the 0-height "checkpoint" (window [0..=0], so its
/// Merkle root is its own hash). Chain work 0x800 = node-captured cumulative
/// at height 0 (one block's worth under the Core proof formula).
pub const GENESIS: Checkpoint = Checkpoint {
    height: 0,
    hash: Hash256::from_stored(H_GENESIS),
    nbits: 0x2000_1fff,
    time: 1_614_369_600,
    chainwork: U256::from_limbs([0x800, 0, 0, 0]),
    merkle_root: Hash256::from_stored(H_GENESIS),
};

/// The five Core checkpoints (spec 15 §3.15 / `chainparams.cpp`).
pub const MAINNET: &[Checkpoint] = &[
    // h=5145, nBits 0x1d1b8ff1, time 1614964862
    Checkpoint {
        height: 5145,
        hash: Hash256::from_stored(H_5145),
        nbits: 0x1d1b8ff1,
        time: 1614964862,
        chainwork: U256::from_limbs([0x70aaf345ec, 0, 0, 0]),
        merkle_root: Hash256::from_stored(M_5145),
    },
    // h=35000, nBits 0x1d13f74e, time 1618621650
    Checkpoint {
        height: 35000,
        hash: Hash256::from_stored(H_35000),
        nbits: 0x1d13f74e,
        time: 1618621650,
        chainwork: U256::from_limbs([0x67ee70f7af0, 0, 0, 0]),
        merkle_root: Hash256::from_stored(M_35000),
    },
    // h=61900, nBits 0x1d116a0d, time 1621916553
    Checkpoint {
        height: 61900,
        hash: Hash256::from_stored(H_61900),
        nbits: 0x1d116a0d,
        time: 1621916553,
        chainwork: U256::from_limbs([0xd69a4fc6f3e, 0, 0, 0]),
        merkle_root: Hash256::from_stored(M_61900),
    },
    // h=394273, nBits 0x1d009b3f, time 1662608883
    Checkpoint {
        height: 394273,
        hash: Hash256::from_stored(H_394273),
        nbits: 0x1d009b3f,
        time: 1662608883,
        chainwork: U256::from_limbs([0xe33b9f63fb519, 0, 0, 0]),
        merkle_root: Hash256::from_stored(M_394273),
    },
    // h=1352257, nBits 0x1d04e910, time 1779917349
    Checkpoint {
        height: 1352257,
        hash: Hash256::from_stored(H_1352257),
        nbits: 0x1d04e910,
        time: 1779917349,
        chainwork: U256::from_limbs([0x1995158ec834f2, 0, 0, 0]),
        merkle_root: Hash256::from_stored(M_1352257),
    },
];

/// Height at which `nMinimumChainWork` applies (the last Core checkpoint).
pub const MINIMUM_CHAIN_WORK_HEIGHT: u64 = 1_352_257;

/// `nMinimumChainWork` for mainnet (node-captured; equals the checkpoint
/// chain work at 1352257).
pub const MINIMUM_CHAIN_WORK: U256 = U256::from_limbs([0x1995158ec834f2, 0, 0, 0]);

/// Merkle root over a window of block ids: double-SHA256 tree, odd node
/// duplicated (P1-A1 [`merkle_root`]). For a checkpoint window the input is
/// the 10,000 block hashes `[max(0, h - 9999) ..= h]`.
pub fn header_window_root(ids: &[Hash256]) -> Hash256 {
    merkle_root(ids)
}

/// A loaded, validated checkpoint table.
#[derive(Debug, Clone)]
pub struct CheckpointTable {
    entries: Vec<Checkpoint>,
}

impl CheckpointTable {
    /// Validate and load a table.
    ///
    /// Fails with typed [`StoreError`]s (never a panic — rule 5):
    /// - heights must be strictly ascending (no duplicates);
    /// - all five Core checkpoints must be present with hash-exact matches;
    /// - the checkpoint at [`MINIMUM_CHAIN_WORK_HEIGHT`] must carry at least
    ///   [`MINIMUM_CHAIN_WORK`] of cumulative work (`nMinimumChainWork`).
    ///
    /// Extra (non-Core) checkpoints are allowed and sorted alongside.
    pub fn load(entries: &[Checkpoint]) -> Result<Self, StoreError> {
        for pair in entries.windows(2) {
            if pair[0].height == pair[1].height {
                return Err(StoreError::DuplicateCheckpoint {
                    height: pair[0].height,
                });
            }
            if pair[0].height > pair[1].height {
                return Err(StoreError::UnsortedCheckpoints {
                    height: pair[1].height,
                });
            }
        }
        for core in MAINNET.iter() {
            match entries.iter().find(|c| c.height == core.height) {
                None => {
                    return Err(StoreError::MissingCheckpoint {
                        height: core.height,
                    });
                }
                Some(c) if c.hash != core.hash => {
                    return Err(StoreError::CheckpointHashMismatch {
                        height: core.height,
                    });
                }
                Some(_) => {}
            }
        }
        if let Some(c) = entries
            .iter()
            .find(|c| c.height == MINIMUM_CHAIN_WORK_HEIGHT)
            && c.chainwork < MINIMUM_CHAIN_WORK
        {
            return Err(StoreError::BelowMinimumChainWork {
                height: c.height,
                have: c.chainwork,
                minimum: MINIMUM_CHAIN_WORK,
            });
        }
        Ok(Self {
            entries: entries.to_vec(),
        })
    }

    /// Look up a checkpoint by exact height.
    pub fn get(&self, height: u64) -> Option<Checkpoint> {
        self.entries.iter().find(|c| c.height == height).copied()
    }

    /// The highest checkpoint in the table.
    pub fn latest(&self) -> Option<Checkpoint> {
        self.entries.last().copied()
    }

    /// Number of entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the table is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// All entries, ascending by height.
    pub fn as_slice(&self) -> &[Checkpoint] {
        &self.entries
    }
}

/// Stored (wire) order byte arrays for the embedded constants above.
const H_5145: [u8; 32] = [
    0x64, 0xc9, 0xcc, 0x82, 0xf0, 0x5f, 0x43, 0x26, 0xe4, 0x9f, 0xd4, 0xb2, 0x1a, 0x48, 0x49, 0x4b,
    0x02, 0xb1, 0x2a, 0x70, 0x7d, 0xe6, 0x7a, 0x47, 0xc7, 0xe8, 0xe1, 0x10, 0x2b, 0x0f, 0x1d, 0x9b,
];
const M_5145: [u8; 32] = [
    0x53, 0xe7, 0x2d, 0x8a, 0xda, 0xb8, 0x5f, 0x2b, 0x36, 0x68, 0x70, 0x18, 0x38, 0x77, 0x52, 0x9a,
    0x1d, 0x50, 0xd9, 0xa1, 0xb4, 0x7e, 0x2a, 0x05, 0x0c, 0x6e, 0x57, 0xad, 0x83, 0x13, 0x93, 0xf6,
];
const H_35000: [u8; 32] = [
    0xb4, 0xfb, 0x19, 0x1f, 0x3e, 0xf4, 0x14, 0x15, 0x57, 0xae, 0xf8, 0xaa, 0xfa, 0x70, 0x0d, 0x31,
    0x2e, 0x54, 0x99, 0xcb, 0xde, 0x4a, 0x30, 0x79, 0xfa, 0xa7, 0x8c, 0xf5, 0x8c, 0x0c, 0x41, 0x4f,
];
const M_35000: [u8; 32] = [
    0xa3, 0x48, 0x4f, 0x95, 0xdc, 0xb7, 0xfa, 0x5b, 0x58, 0x6a, 0xaf, 0xd7, 0x45, 0x4a, 0xd6, 0x2c,
    0x9a, 0xc1, 0x34, 0xa8, 0x59, 0x7f, 0xab, 0xe9, 0x52, 0xb5, 0x3b, 0xbe, 0x39, 0x9c, 0x0c, 0xc9,
];
const H_61900: [u8; 32] = [
    0xc1, 0x46, 0xfc, 0x62, 0x44, 0xfe, 0x4d, 0x71, 0x55, 0x9f, 0x4f, 0xef, 0x16, 0xa3, 0x86, 0xf1,
    0xfc, 0xed, 0xa6, 0xe5, 0xef, 0xa3, 0xda, 0x3c, 0xa1, 0xeb, 0xe9, 0x80, 0x6c, 0xc8, 0xf2, 0x5c,
];
const M_61900: [u8; 32] = [
    0x0e, 0x17, 0x44, 0x05, 0x26, 0x2e, 0xe8, 0x31, 0x30, 0xd5, 0x81, 0xd5, 0x0c, 0x03, 0x39, 0xa7,
    0xf4, 0x2f, 0xc4, 0x9a, 0x5c, 0x61, 0xb4, 0x92, 0x83, 0x22, 0x5f, 0x00, 0x11, 0x66, 0x5d, 0x37,
];
const H_394273: [u8; 32] = [
    0x0d, 0xc2, 0x74, 0xa2, 0x88, 0x64, 0xa0, 0x1a, 0x95, 0x39, 0xe6, 0x0a, 0xfd, 0xbc, 0x38, 0xfc,
    0xdb, 0x0f, 0x00, 0x0f, 0xbc, 0x52, 0x55, 0x3c, 0xd3, 0x16, 0x51, 0xc9, 0x75, 0x57, 0xdc, 0x04,
];
const M_394273: [u8; 32] = [
    0xea, 0x8e, 0xde, 0xfb, 0xe0, 0x1d, 0xef, 0x40, 0x76, 0x29, 0xf2, 0xfa, 0xe4, 0x63, 0x64, 0x64,
    0xf9, 0x91, 0x56, 0x03, 0x9e, 0xa1, 0x8f, 0x5f, 0x17, 0x66, 0xa4, 0x5c, 0xb4, 0x22, 0x66, 0xee,
];
const H_1352257: [u8; 32] = [
    0x4c, 0xd8, 0xad, 0x75, 0xb5, 0xe0, 0x3c, 0xf1, 0xf0, 0xbe, 0x24, 0x50, 0x42, 0x33, 0x1d, 0x1b,
    0xec, 0x64, 0xc3, 0x5b, 0x6f, 0xcd, 0x44, 0xd6, 0xd3, 0xeb, 0xe2, 0x9c, 0xc2, 0x3c, 0x6c, 0x97,
];
const M_1352257: [u8; 32] = [
    0xb0, 0x82, 0x85, 0x0f, 0x19, 0xb6, 0x18, 0xe0, 0x21, 0xc1, 0xff, 0xa7, 0xa2, 0x44, 0xc0, 0xb9,
    0xff, 0x35, 0xef, 0xd4, 0xef, 0x22, 0x81, 0x28, 0x9b, 0x26, 0x21, 0x04, 0x67, 0x3f, 0x2a, 0x13,
];
const H_GENESIS: [u8; 32] = [
    0xb7, 0x9e, 0x5d, 0xf0, 0x72, 0x78, 0xb9, 0x56, 0x7a, 0xda, 0x8f, 0xc6, 0x55, 0xff, 0xbf, 0xa9,
    0xd3, 0xf5, 0x86, 0xdc, 0x38, 0xda, 0x3d, 0xd9, 0x30, 0x53, 0x68, 0x6f, 0x41, 0xca, 0xee, 0xa0,
];

#[cfg(test)]
mod tests {
    use super::*;
    use rl_primitives::encoding::{Decodable, Decoder};

    #[test]
    fn mainnet_table_loads() {
        let table = CheckpointTable::load(MAINNET).expect("embedded table must validate");
        assert_eq!(table.len(), 5);
        assert_eq!(
            table.latest().expect("latest").height,
            MINIMUM_CHAIN_WORK_HEIGHT
        );
        assert_eq!(table.get(5145).expect("5145").nbits, 0x1d1b_8ff1);
    }

    #[test]
    fn min_work_constant_matches_last_checkpoint() {
        let last = MAINNET
            .iter()
            .find(|c| c.height == MINIMUM_CHAIN_WORK_HEIGHT)
            .unwrap();
        assert_eq!(last.chainwork, MINIMUM_CHAIN_WORK);
    }

    #[test]
    fn missing_checkpoint_rejected() {
        let rows: Vec<Checkpoint> = MAINNET
            .iter()
            .filter(|c| c.height != 35000)
            .copied()
            .collect();
        let err = CheckpointTable::load(&rows).unwrap_err();
        assert!(
            matches!(err, StoreError::MissingCheckpoint { height: 35000 }),
            "expected MissingCheckpoint, got {err:?}"
        );
    }

    #[test]
    fn wrong_core_hash_rejected() {
        let mut rows: Vec<Checkpoint> = MAINNET.to_vec();
        let bad = Hash256::from_stored([0xaa; 32]);
        for row in &mut rows {
            if row.height == 61900 {
                row.hash = bad;
            }
        }
        let err = CheckpointTable::load(&rows).unwrap_err();
        assert!(
            matches!(err, StoreError::CheckpointHashMismatch { height: 61900 }),
            "expected CheckpointHashMismatch, got {err:?}"
        );
    }

    #[test]
    fn below_minimum_chain_work_rejected() {
        let mut rows: Vec<Checkpoint> = MAINNET.to_vec();
        for row in &mut rows {
            if row.height == MINIMUM_CHAIN_WORK_HEIGHT {
                row.chainwork = MINIMUM_CHAIN_WORK - U256::from(1u64);
            }
        }
        let err = CheckpointTable::load(&rows).unwrap_err();
        assert!(
            matches!(err, StoreError::BelowMinimumChainWork { .. }),
            "expected BelowMinimumChainWork, got {err:?}"
        );
    }

    #[test]
    fn duplicate_and_unsorted_rejected() {
        let mut rows: Vec<Checkpoint> = MAINNET.to_vec();
        rows.insert(1, rows[0]); // adjacent duplicate 5145
        assert!(
            matches!(
                CheckpointTable::load(&rows),
                Err(StoreError::DuplicateCheckpoint { height: 5145 })
            ),
            "expected DuplicateCheckpoint"
        );
        let mut rows: Vec<Checkpoint> = MAINNET.to_vec();
        rows.swap(0, 1);
        assert!(
            matches!(
                CheckpointTable::load(&rows),
                Err(StoreError::UnsortedCheckpoints { height: 5145 })
            ),
            "expected UnsortedCheckpoints"
        );
    }

    #[test]
    fn extra_checkpoints_allowed() {
        let mut rows: Vec<Checkpoint> = MAINNET.to_vec();
        rows.insert(
            0,
            Checkpoint {
                height: 2100,
                hash: Hash256::from_stored([0x11; 32]),
                nbits: 0x2000_ffff,
                time: 1_620_000_000,
                chainwork: U256::from(0x000c_0219_db05u64),
                merkle_root: Hash256::from_stored([0x22; 32]),
            },
        );
        let table = CheckpointTable::load(&rows).expect("superset must load");
        assert_eq!(table.len(), 6);
        assert!(table.get(2100).is_some());
    }

    #[test]
    fn window_root_semantics() {
        let a = Hash256::of(b"a");
        let b = Hash256::of(b"b");
        let c = Hash256::of(b"c");
        let concat2 = |x: &Hash256, y: &Hash256| {
            let mut v = Vec::with_capacity(64);
            v.extend_from_slice(x.as_bytes());
            v.extend_from_slice(y.as_bytes());
            v
        };
        // 1 element: identity.
        assert_eq!(header_window_root(&[a]), a);
        // 2 elements: one pair.
        assert_eq!(header_window_root(&[a, b]), Hash256::of(&concat2(&a, &b)));
        // 3 elements: odd node duplicated — pair(ab) with pair(cc).
        let ab = Hash256::of(&concat2(&a, &b));
        let cc = Hash256::of(&concat2(&c, &c));
        assert_eq!(
            header_window_root(&[a, b, c]),
            Hash256::of(&concat2(&ab, &cc))
        );
        // Genesis window [0..=0]: root is the genesis hash itself.
        assert_eq!(header_window_root(&[GENESIS.hash]), GENESIS.merkle_root);
    }

    #[test]
    fn genesis_constants_match_vector() {
        // Recompute the genesis hash from the vector's raw 80 bytes.
        let raw = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test-vectors/headers/genesis_2100.json"
        ))
        .expect("vector file");
        let v: serde_json::Value = serde_json::from_str(&raw).expect("json");
        let h0 = &v["headers"][0];
        let hx: String = h0["header"].as_str().unwrap().to_string();
        let mut bytes = [0u8; 80];
        for (i, chunk) in hx.as_bytes().chunks_exact(2).enumerate() {
            bytes[i] = u8::from_str_radix(std::str::from_utf8(chunk).unwrap(), 16).unwrap();
        }
        let hdr =
            rl_primitives::block::BlockHeader::decode(&mut Decoder::new(&bytes)).expect("decode");
        assert_eq!(hdr.hash(), GENESIS.hash);
        assert_eq!(GENESIS.nbits, 0x2000_1fff);
        assert_eq!(GENESIS.time, 1_614_369_600);
        assert_eq!(GENESIS.chainwork, U256::from(0x800u64));
    }
}
