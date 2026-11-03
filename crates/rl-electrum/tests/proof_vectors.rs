//! Offline verification of the mainnet proof vectors recorded in
//! `test-vectors/electrum/` by `examples/electrum_probe.rs record`
//! (card P4-A1-2 decision 4): one tx above the header store base
//! (held-header proof, decision 1) and one below it (checkpoint-root
//! proof, decision 2). No network — every branch is re-verified with
//! the pure functions, and the checkpoint anchor is pinned against
//! `crates/rl-spv/checkpoints_mainnet.json` on disk (the same leaves
//! `checkpoint_prefix_root` folds). The files' integrity against
//! `test-vectors/LOCK.sha256` is enforced by `cargo xtask vectors
//! check` (run by the gate).
#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::fs;
use std::path::{Path, PathBuf};

use rl_electrum::{CheckpointAnchor, raw_tx_id, verify_checkpoint_header, verify_tx_merkle};
use rl_primitives::hash::Hash256;
use serde_json::Value;

/// The worktree root (two levels above the crate manifest dir).
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("manifest dir under the repo")
        .to_path_buf()
}

fn load(name: &str) -> Value {
    let path = repo_root().join(format!("test-vectors/electrum/{name}"));
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).expect("vector parses")
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).expect("hex"))
        .collect()
}

/// The checks common to both vectors (decisions 1 + 4): the raw tx
/// re-hashes to the claimed txid, the tx branch folds to the header's
/// merkle root, the header re-hashes to the recorded block hash — which
/// the probe pinned against the node's `getblockhash` (cross-source
/// block identity).
fn check_common(v: &Value) {
    let txid =
        Hash256::from_display_hex(v["tx"]["txid"].as_str().unwrap()).expect("txid is display hex");
    let raw = hex(v["tx"]["raw"].as_str().unwrap());
    assert_eq!(
        raw_tx_id(&raw),
        txid,
        "the raw tx must re-hash to the claimed txid"
    );
    let pos = v["tx"]["merkle"]["pos"].as_u64().expect("merkle pos");
    let branch: Vec<Hash256> = v["tx"]["merkle"]["branch"]
        .as_array()
        .expect("merkle branch array")
        .iter()
        .map(|b| {
            Hash256::from_display_hex(b.as_str().expect("branch entry is hex"))
                .expect("branch entry decodes")
        })
        .collect();
    let hdr_root = Hash256::from_display_hex(v["block"]["merkle_root"].as_str().unwrap())
        .expect("merkle_root is display hex");
    verify_tx_merkle(&txid, pos, &branch, &hdr_root)
        .expect("the tx branch folds to the header's merkle root");

    // The header's wire bytes re-hash to the recorded block hash.
    let header_bytes = hex(v["block"]["header"].as_str().unwrap());
    let header_hash = Hash256::of(&header_bytes);
    assert_eq!(
        header_hash.to_display_hex(),
        v["block"]["hash"].as_str().unwrap(),
        "sha256d(header) must equal the recorded block hash"
    );
    assert_eq!(
        v["block"]["rpc_getblockhash"], v["block"]["hash"],
        "the probe pinned the block identity against RPC getblockhash"
    );
}

/// The above-base vector: held-header path, no checkpoint section.
#[test]
fn above_store_base_proves() {
    let v = load("above_store_base.json");
    assert!(
        v["checkpoint"].is_null(),
        "above-base carries no checkpoint proof"
    );
    let base = v["provenance"]["checkpoint_table"].is_string();
    assert!(base, "provenance names the checkpoint table");
    assert!(
        v["height"].as_u64().unwrap() >= 1_460_000,
        "height is at/above the base"
    );
    check_common(&v);
}

/// The below-base vector: the header proof must verify against the
/// checkpoint table's root before the tx may be trusted (decision 2).
#[test]
fn below_store_base_proves_against_the_table() {
    let v = load("below_store_base.json");
    assert!(
        v["height"].as_u64().unwrap() < 1_460_000,
        "height is below the base"
    );
    check_common(&v);

    let cp = &v["checkpoint"];
    // Pin the anchor against the embedded table on disk: the row the
    // probe recorded must still match the committed table (same leaves).
    let table_path = repo_root().join("crates/rl-spv/checkpoints_mainnet.json");
    let table_text =
        fs::read_to_string(&table_path).unwrap_or_else(|e| panic!("{}: {e}", table_path.display()));
    let table: Value = serde_json::from_str(&table_text).expect("table parses");
    let row = table["checkpoints"]
        .as_array()
        .expect("checkpoints array")
        .iter()
        .find(|r| r["height"] == cp["height"])
        .expect("the table still has the recorded row");
    assert_eq!(row["hash"], cp["row"]["hash"], "table row hash moved");
    assert_eq!(
        row["merkleRoot"], cp["row"]["merkleRoot"],
        "table row merkle root moved"
    );
    let anchor = CheckpointAnchor {
        height: cp["height"].as_u64().unwrap(),
        root: Hash256::from_display_hex(cp["row"]["merkleRoot"].as_str().unwrap()).unwrap(),
    };
    // The server-reported root equals the table root byte-for-byte
    // (a forged cp_height root fails here).
    let reported = Hash256::from_display_hex(cp["proof"]["root"].as_str().unwrap()).unwrap();
    assert_eq!(reported, anchor.root, "reported root != table root");
    // And the header branch folds to that root.
    let header_bytes = hex(v["block"]["header"].as_str().unwrap());
    let header_hash = Hash256::of(&header_bytes);
    let branch: Vec<Hash256> = cp["proof"]["branch"]
        .as_array()
        .expect("cp proof branch array")
        .iter()
        .map(|b| {
            Hash256::from_display_hex(b.as_str().expect("cp branch entry is hex"))
                .expect("cp branch entry decodes")
        })
        .collect();
    verify_checkpoint_header(
        &header_hash,
        v["height"].as_u64().unwrap(),
        &branch,
        &reported,
        &anchor,
    )
    .expect("the header branch folds to the checkpoint table's root");
}
