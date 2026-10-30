//! Embedded mainnet checkpoint table (spec 15 / PLAN §5.13).
//!
//! Every 10,000 blocks a checkpoint carries (height, hash, nBits, time,
//! cumulative chain work) plus the **header Merkle root** for that height —
//! [`checkpoint_prefix_root`] of the ids `[0..=h]`, i.e. the **full prefix
//! from genesis**: the same tree ElectrumX builds for
//! `blockchain.block.header(height, cp_height)` proofs (its `cp_height`
//! convention), consumed by P3's Electrum checkpoint proofs (§5.11 / PLAN 650).
//!
//! That construction has exactly **one implementation** in the crate —
//! [`checkpoint_prefix_root`] (A2-F-R F1): leaves are the stored bytes as-is
//! (the internal/wire digests since P2-BO-1), interior nodes are plain
//! double-SHA256 of `left ‖ right` in raw byte order, an odd level
//! duplicates its last node, and no byte is reversed anywhere — the root
//! stays in stored (internal) order, exactly the digest the wire carries.
//! It is a one-line delegate to `rl_primitives::merkle::merkle_root`
//! (P2-BO-2). [`header_window_root`] is the store-level entry point that
//! delegates to it, and P2-A5-2's
//! [`crate::gen_checkpoints::prefix_root`] delegates to it as well — the
//! two front ends can never diverge.
//!
//! Hash / nBits / time / chain work were captured from the Raptoreum Core
//! node (develop@458a069) and cross-checked against
//! `test-vectors/headers/checkpoint_*.json`. The Merkle roots come from
//! P2-A5-2's committed table (`crates/rl-spv/checkpoints_mainnet.json`,
//! generated against live ElectrumX and cross-checked there; its 5145 and
//! 1352257 roots match ElectrumX as recorded on the P2-A5-2 thread, and its
//! ERRATA entry covers this convention). Hash and Merkle-root byte arrays
//! are **stored (internal/wire) order** — the byte reversal of the display
//! hex the vector files' `hash` fields and the A5-2 table's strings print
//! (the table's genesis row is the display form of `H_GENESIS`), hence
//! [`Hash256::from_stored`].

use rl_primitives::hash::Hash256;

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
    /// Header Merkle root over the full prefix `[0..=height]` (ElectrumX's
    /// `cp_height` convention — the tree covers all headers from genesis).
    pub merkle_root: Hash256,
}

/// Mainnet genesis anchor: the 0-height "checkpoint" (prefix [0..=0], so its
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

/// Header Merkle root over the given block ids — the **single** ElectrumX
/// `cp_height` construction in the crate (A2-F-R F1): each leaf is the
/// stored (internal/wire) hash as-is (since P2-BO-1); interior nodes are
/// plain double-SHA256 of `left ‖ right` in raw byte order, an odd level
/// duplicates its last node, and no byte is reversed anywhere — the root
/// stays in stored (internal) order. `n == 1` is the identity (a lone leaf is its own root, so the
/// genesis-only checkpoint's Merkle root is the genesis hash itself);
/// `n == 0` returns the zero hash, keeping the function total.
///
/// For a checkpoint at height `h` the input is the **full prefix** of block
/// hashes `[0..=h]` — ElectrumX's `cp_height` convention (its root covers
/// all headers from genesis), not a trailing window. This is the function
/// P3 recomputes checkpoint roots with, and P2-A5-2's
/// [`crate::gen_checkpoints::prefix_root`] (live-verified against ElectrumX,
/// e.g. the 5145/1352257 rows pinned in
/// `checkpoint_roots_match_electrumx`) delegates to it — one
/// implementation, two front ends. This **is**
/// `rl_primitives::merkle::merkle_root` — a one-line delegate (P2-BO-2):
/// since P2-BO-1, `Hash256::of` holds Core's internal byte order, so that
/// pairing rule is exactly ElectrumX's.
#[must_use]
pub fn checkpoint_prefix_root(hashes: &[Hash256]) -> Hash256 {
    // One-line delegate (P2-BO-2): `merkle_root` is Core's `ComputeMerkleRoot`
    // pairing rule over the stored bytes as-is (internal/wire digests since
    // P2-BO-1), with no reversal at any level. `n == 0` yields the zero hash
    // and `n == 1` the lone leaf through the delegate, so the function stays
    // total.
    rl_primitives::merkle::merkle_root(hashes)
}

/// Header Merkle root over the given block ids — store-level entry point
/// delegating to [`checkpoint_prefix_root`] (the single ElectrumX
/// `cp_height` implementation; A2-F-R F1). For a checkpoint at height `h`
/// the input is the full prefix of block hashes `[0..=h]`.
#[must_use]
pub fn header_window_root(ids: &[Hash256]) -> Hash256 {
    checkpoint_prefix_root(ids)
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
    0x9b, 0x1d, 0x0f, 0x2b, 0x10, 0xe1, 0xe8, 0xc7, 0x47, 0x7a, 0xe6, 0x7d, 0x70, 0x2a, 0xb1, 0x02,
    0x4b, 0x49, 0x48, 0x1a, 0xb2, 0xd4, 0x9f, 0xe4, 0x26, 0x43, 0x5f, 0xf0, 0x82, 0xcc, 0xc9, 0x64,
];
const M_5145: [u8; 32] = [
    0x13, 0x34, 0xa7, 0x87, 0x61, 0x0a, 0xcf, 0x6f, 0x20, 0x88, 0xc3, 0x9d, 0x67, 0x1f, 0xff, 0x13,
    0x0a, 0x31, 0xb7, 0x84, 0x13, 0x0c, 0xf1, 0x7b, 0x0e, 0x36, 0x1e, 0x17, 0x60, 0xd1, 0xe6, 0x42,
];
const H_35000: [u8; 32] = [
    0x4f, 0x41, 0x0c, 0x8c, 0xf5, 0x8c, 0xa7, 0xfa, 0x79, 0x30, 0x4a, 0xde, 0xcb, 0x99, 0x54, 0x2e,
    0x31, 0x0d, 0x70, 0xfa, 0xaa, 0xf8, 0xae, 0x57, 0x15, 0x14, 0xf4, 0x3e, 0x1f, 0x19, 0xfb, 0xb4,
];
const M_35000: [u8; 32] = [
    0x52, 0x0b, 0x51, 0x8c, 0xfa, 0x5c, 0xff, 0xc7, 0x63, 0x0b, 0xcd, 0x0d, 0x37, 0x79, 0x98, 0xc4,
    0x79, 0xe2, 0xa4, 0x09, 0x99, 0xe9, 0xbf, 0x88, 0x13, 0xb3, 0x3f, 0x5f, 0x1b, 0x56, 0x70, 0x1c,
];
const H_61900: [u8; 32] = [
    0x5c, 0xf2, 0xc8, 0x6c, 0x80, 0xe9, 0xeb, 0xa1, 0x3c, 0xda, 0xa3, 0xef, 0xe5, 0xa6, 0xed, 0xfc,
    0xf1, 0x86, 0xa3, 0x16, 0xef, 0x4f, 0x9f, 0x55, 0x71, 0x4d, 0xfe, 0x44, 0x62, 0xfc, 0x46, 0xc1,
];
const M_61900: [u8; 32] = [
    0xad, 0x25, 0xf0, 0x66, 0x55, 0x7d, 0x4e, 0xa4, 0xd6, 0x8b, 0x13, 0xe1, 0xe2, 0xb4, 0xf0, 0xbd,
    0xe8, 0x9d, 0x07, 0x88, 0xfa, 0x82, 0x3b, 0xee, 0x3e, 0x37, 0xaa, 0xda, 0x77, 0x79, 0x15, 0x15,
];
const H_394273: [u8; 32] = [
    0x04, 0xdc, 0x57, 0x75, 0xc9, 0x51, 0x16, 0xd3, 0x3c, 0x55, 0x52, 0xbc, 0x0f, 0x00, 0x0f, 0xdb,
    0xfc, 0x38, 0xbc, 0xfd, 0x0a, 0xe6, 0x39, 0x95, 0x1a, 0xa0, 0x64, 0x88, 0xa2, 0x74, 0xc2, 0x0d,
];
const M_394273: [u8; 32] = [
    0x74, 0xcf, 0x76, 0x93, 0x0d, 0x68, 0x50, 0x4b, 0x29, 0x76, 0x4d, 0x5a, 0x20, 0xd6, 0xbe, 0x7a,
    0x85, 0x9c, 0xe8, 0x3f, 0x43, 0x52, 0x7d, 0x81, 0xa5, 0x37, 0xbb, 0x78, 0x6e, 0x3f, 0x52, 0x87,
];
const H_1352257: [u8; 32] = [
    0x97, 0x6c, 0x3c, 0xc2, 0x9c, 0xe2, 0xeb, 0xd3, 0xd6, 0x44, 0xcd, 0x6f, 0x5b, 0xc3, 0x64, 0xec,
    0x1b, 0x1d, 0x33, 0x42, 0x50, 0x24, 0xbe, 0xf0, 0xf1, 0x3c, 0xe0, 0xb5, 0x75, 0xad, 0xd8, 0x4c,
];
const M_1352257: [u8; 32] = [
    0x47, 0x68, 0xf2, 0xbb, 0x63, 0xf9, 0xfc, 0x70, 0xcf, 0x89, 0x0b, 0x4b, 0x58, 0x01, 0x1e, 0x28,
    0x59, 0x27, 0xaa, 0x26, 0x80, 0xfd, 0x1a, 0xa6, 0xdc, 0x21, 0xec, 0x7f, 0xaf, 0x86, 0x5f, 0x57,
];
const H_GENESIS: [u8; 32] = [
    0xa0, 0xee, 0xca, 0x41, 0x6f, 0x68, 0x53, 0x30, 0xd9, 0x3d, 0xda, 0x38, 0xdc, 0x86, 0xf5, 0xd3,
    0xa9, 0xbf, 0xff, 0x55, 0xc6, 0x8f, 0xda, 0x7a, 0x56, 0xb9, 0x78, 0x72, 0xf0, 0x5d, 0x9e, 0xb7,
];

#[cfg(test)]
mod tests {
    use super::*;
    use rl_primitives::encoding::{Decodable, Decoder};
    use rl_primitives::hash::sha256d;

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
    fn prefix_root_semantics() {
        // The ElectrumX `cp_height` construction (single implementation:
        // [`checkpoint_prefix_root`], a delegate to `rl_primitives::merkle::
        // merkle_root` since P2-BO-2): leaves are the stored bytes as-is
        // (internal/wire digests), interior nodes are plain sha256d of
        // left‖right in raw order, an odd level duplicates its last node,
        // and no byte is reversed anywhere. Hand-built expectations below,
        // so any regression to a per-level-reversal tree fails this test.
        let a = Hash256::of(b"a");
        let b = Hash256::of(b"b");
        let c = Hash256::of(b"c");
        // Leaf bytes = the stored bytes as-is (internal/wire digests).
        let raw = |h: &Hash256| *h.as_bytes();
        // Plain double-SHA256, raw digest bytes (no reversal).
        let pair = |x: &[u8; 32], y: &[u8; 32]| -> [u8; 32] {
            let mut buf = [0u8; 64];
            buf[..32].copy_from_slice(x);
            buf[32..].copy_from_slice(y);
            sha256d(&buf)
        };
        // Tree top = the stored root, no reversal (P2-BO-1 onward).
        let stored_top = |top: [u8; 32]| Hash256::from_stored(top);
        // Prefix [0..=0] (one leaf): the root is the leaf itself.
        assert_eq!(header_window_root(&[a]), a);
        // Empty input: total function, zero hash.
        assert_eq!(checkpoint_prefix_root(&[]), Hash256::from_stored([0u8; 32]));
        // Prefix [0..=1] (two leaves): one pair of the raw digests.
        assert_eq!(
            header_window_root(&[a, b]),
            stored_top(pair(&raw(&a), &raw(&b)))
        );
        // Prefix [0..=2] (three leaves): odd node duplicated — pair(ab) with
        // pair(cc), no reversal.
        assert_eq!(
            checkpoint_prefix_root(&[a, b, c]),
            stored_top(pair(&pair(&raw(&a), &raw(&b)), &pair(&raw(&c), &raw(&c))))
        );
        // Genesis prefix [0..=0]: root is the genesis hash itself.
        assert_eq!(header_window_root(&[GENESIS.hash]), GENESIS.merkle_root);
        // One implementation: the gen_checkpoints front end agrees on the
        // same data (raw-digest leaves in, same root out).
        let leaves = [raw(&a), raw(&b), raw(&c)];
        assert_eq!(
            header_window_root(&[a, b, c]),
            crate::gen_checkpoints::prefix_root(&leaves, 3)
        );
    }

    #[test]
    fn checkpoint_prefix_root_matches_independent_vectors() {
        // Construction-biting (A2-F-R F1): recompute prefix roots from
        // `test-vectors/headers/genesis_2100.json` (heights 0..=2100) at
        // n = 2, 3, 4 and 2101 leaves, pinned against values computed
        // independently with Python `hashlib` (sha256d tree over the stored
        // bytes as-is, odd-node duplication, no reversal — display-form
        // strings). The n = 2..4 pins equal the reviewer's ElectrumX
        // counterexample values; the per-level-reversal tree disagrees with
        // all of them for n ≥ 2.
        let raw = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test-vectors/headers/genesis_2100.json"
        ))
        .expect("vector file");
        let v: serde_json::Value = serde_json::from_str(&raw).expect("json");
        let leaves: Vec<Hash256> = v["headers"]
            .as_array()
            .expect("headers array")
            .iter()
            .take(2101)
            .map(|h| {
                let hx: String = h["header"].as_str().expect("header hex").to_string();
                let mut bytes = [0u8; 80];
                for (i, chunk) in hx.as_bytes().chunks_exact(2).enumerate() {
                    bytes[i] = u8::from_str_radix(std::str::from_utf8(chunk).unwrap(), 16).unwrap();
                }
                rl_primitives::block::BlockHeader::decode(&mut Decoder::new(&bytes))
                    .expect("decode")
                    .hash()
            })
            .collect();
        assert_eq!(leaves.len(), 2101);
        let pins: [(usize, &str); 4] = [
            (
                2,
                "6315015e4bc6649844d8e21c8c3f02cd2f22b9c0428edfde3a8cfd1bec1b0ea5",
            ),
            (
                3,
                "5a6fa4362aa2559e282f0f8f99912388d4ebb8bea1b1a492caa68da5dec0b699",
            ),
            (
                4,
                "8907ce3b012120356312de747fd95d4e36be2f4f0740a5f9cb5fd317acd9a1bc",
            ),
            (
                2101,
                "195f21df631ff76ab5bf07732db80da4fd29dc85899cc5f4a656bcd91c5d950b",
            ),
        ];
        for (n, pin) in pins {
            assert_eq!(
                checkpoint_prefix_root(&leaves[..n]).to_string(),
                pin,
                "prefix root at n={n}"
            );
        }
    }

    #[test]
    fn checkpoint_roots_match_electrumx() {
        // The two values recorded against live ElectrumX by P2-A5-2 (comment
        // 298; also its committed checkpoints_mainnet.json and ERRATA entry),
        // display form — the `Display` hex of the stored (internal-order)
        // roots (P2-BO-2).
        let c5145 = MAINNET.iter().find(|c| c.height == 5145).unwrap();
        let c1352257 = MAINNET.iter().find(|c| c.height == 1_352_257).unwrap();
        assert_eq!(
            c5145.merkle_root.to_string(),
            "42e6d160171e360e7bf10c1384b7310a13ff1f679dc388206fcf0a6187a73413"
        );
        assert_eq!(
            c1352257.merkle_root.to_string(),
            "575f86af7fec21dca61afd8026aa2759281e01584b0b89cf70fcf963bbf26847"
        );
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
