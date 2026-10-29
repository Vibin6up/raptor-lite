//! Checkpoint loader matrix: every failure class is a typed `StoreError`
//! (AGENTS rule 5 — no panics on bad data), and the embedded mainnet
//! constants are cross-checked against `test-vectors/headers/checkpoint_*.json`.

use rl_primitives::Hash256;
use rl_spv::store::checkpoints::{Checkpoint, CheckpointTable, MAINNET};
use rl_spv::store::{StoreError, U256};

#[test]
fn mainnet_table_loads_with_five_checkpoints() {
    let t = CheckpointTable::load(MAINNET).expect("mainnet table");
    assert_eq!(t.len(), 5);
    assert!(t.get(5145).is_some());
    assert!(t.get(1352257).is_some());
    let latest = t.latest().expect("latest");
    assert_eq!(latest.height, 1352257);
}

#[test]
fn missing_core_height_is_typed_error() {
    for (i, cp) in MAINNET.iter().enumerate() {
        let mut v = Vec::with_capacity(4);
        for c in MAINNET {
            if c.height != cp.height {
                v.push(*c);
            }
        }
        let err = CheckpointTable::load(&v).expect_err("missing one");
        assert!(
            matches!(err, StoreError::MissingCheckpoint { height: h } if h == cp.height),
            "dropped height {} (entry {i}) but got {err:?}",
            cp.height
        );
    }
}

#[test]
fn wrong_hash_is_typed_error() {
    let mut v = MAINNET.to_vec();
    v[0].hash = Hash256::ZERO; // != the real 5145 hash
    let err = CheckpointTable::load(&v).expect_err("hash mismatch");
    assert!(
        matches!(err, StoreError::CheckpointHashMismatch { height: 5145 }),
        "got {err:?}"
    );
}

#[test]
fn below_minimum_work_at_1352257_is_typed_error() {
    let mut v = MAINNET.to_vec();
    v[4].chainwork -= U256::from(1u64);
    let err = CheckpointTable::load(&v).expect_err("min work");
    assert!(
        matches!(
            err,
            StoreError::BelowMinimumChainWork {
                height: 1352257,
                ..
            }
        ),
        "got {err:?}"
    );
}

#[test]
fn unsorted_and_duplicate_heights_are_typed_errors() {
    let mut v = MAINNET.to_vec();
    v.swap(0, 1); // 35000 before 5145
    assert!(
        matches!(
            CheckpointTable::load(&v),
            Err(StoreError::UnsortedCheckpoints { .. })
        ),
        "expected UnsortedCheckpoints"
    );

    let mut d = MAINNET.to_vec();
    d.insert(1, d[0]); // duplicate 5145, still non-decreasing
    assert!(
        matches!(
            CheckpointTable::load(&d),
            Err(StoreError::DuplicateCheckpoint { height: 5145 })
        ),
        "expected DuplicateCheckpoint"
    );
}

#[test]
fn extra_non_core_checkpoint_is_allowed() {
    let mut v = MAINNET.to_vec();
    v.insert(
        3,
        Checkpoint {
            height: 100_000,
            hash: Hash256::of(b"extra checkpoint"),
            nbits: 0x1d_00_00_00,
            time: 1_700_000_000,
            chainwork: U256::MAX,
            merkle_root: Hash256::of(b"window"),
        },
    );
    let t = CheckpointTable::load(&v).expect("extra allowed");
    assert_eq!(t.len(), 6);
    assert!(t.get(100_000).is_some());
}

/// Hex of the stored bytes verbatim (no reversal) — the byte string exactly
/// as recorded in the vector files (display order; see
/// `rl_spv::chain::hashes` for the two hash byte orders).
fn hex_of(b: &[u8; 32]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Embedded constants (nBits / time / hash) vs the recorded vector files.
#[test]
fn embedded_constants_match_vector_files() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-vectors/headers");
    let pairs = [
        (&MAINNET[0], "checkpoint_0005145"),
        (&MAINNET[1], "checkpoint_0035000"),
        (&MAINNET[2], "checkpoint_0061900"),
        (&MAINNET[3], "checkpoint_0394273"),
        (&MAINNET[4], "checkpoint_1352257"),
    ];
    for (cp, name) in pairs {
        let text = std::fs::read_to_string(path.join(format!("{name}.json")))
            .unwrap_or_else(|e| panic!("read {name}: {e}"));
        let v: serde_json::Value =
            serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {name}: {e}"));
        let hs = v["headers"].as_array().expect("headers");
        let entry = hs
            .iter()
            .find(|e| e["height"].as_u64() == Some(cp.height))
            .unwrap_or_else(|| panic!("{name}: no entry at {}", cp.height));
        let bits = u32::from_str_radix(
            entry["bits"]
                .as_str()
                .expect("bits")
                .trim_start_matches("0x"),
            16,
        )
        .expect("bits");
        assert_eq!(bits, cp.nbits, "{name}: nBits");
        assert_eq!(
            entry["timestamp"].as_u64().expect("ts") as u32,
            cp.time,
            "{name}: time"
        );
        assert_eq!(
            entry["hash"].as_str().expect("hash"),
            hex_of(cp.hash.as_bytes()),
            "{name}: hash"
        );
    }
}
