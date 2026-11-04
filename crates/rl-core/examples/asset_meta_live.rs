//! Live check (card P4-A3, decision 4): resolve two mainnet assets
//! through the ladder's rung 2 — Electrum `transaction.get` plus A1-2's
//! proof against block headers fetched from the local node — and verify
//! their decimals. NOT a test; run manually:
//!
//!     cargo run -p rl-core --release --example asset_meta_live
//!
//! Read-only node RPC (`127.0.0.1:18776`, cookie auth) supplies the
//! block heights and headers; the raw txs and merkle proofs come from
//! ElectrumX `x1.raptoreum.com:50001`.
#![allow(clippy::expect_used, clippy::unwrap_used)] // live probe: panic with the cause

use std::collections::BTreeMap;

use rl_core::asset_meta::{MetaSource, resolve};
use rl_electrum::{CheckpointAnchor, ElectrumClient, Endpoint, HeldHeaders};
use rl_primitives::block::BlockHeader;
use rl_primitives::hash::Hash256;
use rusqlite::Connection;

const INODEZ: &str = "e50495b6b3ac6283937abc96892c9725bb23b7a5bf848b15b1a8cafe02cfd936";
const RAPTOR_LITE: &str = "5b53dae749f1f06a62407d18805791974af67a798f4353f064ed183215198352";
const ELECTRUM_HOST: &str = "x1.raptoreum.com";
const ELECTRUM_PORT: u16 = 50001;
const NODE_RPC: &str = "http://127.0.0.1:18776";

/// "The headers we hold" for this probe: exactly the blocks the two
/// creating NewAsset txs were mined in.
#[derive(Clone)]
struct NodeHeaders {
    base: u64,
    tip: u64,
    map: BTreeMap<u64, BlockHeader>,
}

impl HeldHeaders for NodeHeaders {
    fn base(&self) -> u64 {
        self.base
    }
    fn tip(&self) -> u64 {
        self.tip
    }
    fn header_at(&self, height: u64) -> Option<BlockHeader> {
        self.map.get(&height).cloned()
    }
}

/// One read-only JSON-RPC call to the local node (cookie basic auth).
async fn rpc(
    http: &reqwest::Client,
    user: &str,
    pass: &str,
    method: &str,
    params: &str,
) -> serde_json::Value {
    let body =
        format!("{{\"jsonrpc\":\"1.0\",\"id\":1,\"method\":\"{method}\",\"params\":[{params}]}}");
    let resp = http
        .post(NODE_RPC)
        .header("content-type", "application/json")
        .basic_auth(user, Some(pass))
        .body(body)
        .send()
        .await
        .expect("node rpc unreachable");
    let text = resp.text().await.expect("node rpc reply");
    let v: serde_json::Value = serde_json::from_str(&text).expect("node rpc json");
    if v.get("error")
        .is_some_and(|e| e != &serde_json::Value::Null)
    {
        panic!("node rpc error for {method}: {v}");
    }
    v["result"].clone()
}

/// The height a tx was mined in (`getrawtransaction <id> true`).
/// Raptoreum Core's verbose reply carries the height under `height`,
/// not Bitcoin's `blockheight`.
async fn tx_height(http: &reqwest::Client, user: &str, pass: &str, id: &str) -> u64 {
    let v = rpc(
        http,
        user,
        pass,
        "getrawtransaction",
        &format!("\"{id}\", true"),
    )
    .await;
    v["height"].as_u64().expect("height present (txindex on)")
}

/// The block header at `height` (display-order hashes → `from_display_hex`).
async fn fetch_header(http: &reqwest::Client, user: &str, pass: &str, height: u64) -> BlockHeader {
    let hash: String = rpc(http, user, pass, "getblockhash", &format!("{height}"))
        .await
        .as_str()
        .expect("getblockhash")
        .to_string();
    let h = rpc(
        http,
        user,
        pass,
        "getblockheader",
        &format!("\"{hash}\", true"),
    )
    .await;
    BlockHeader {
        version: h["version"].as_i64().expect("version") as u32,
        prev_block: Hash256::from_display_hex(
            h["previousblockhash"].as_str().expect("previousblockhash"),
        )
        .expect("previousblockhash hex"),
        merkle_root: Hash256::from_display_hex(h["merkleroot"].as_str().expect("merkleroot"))
            .expect("merkleroot hex"),
        time: h["time"].as_i64().expect("time") as u32,
        bits: u32::from_str_radix(h["bits"].as_str().expect("bits"), 16).expect("bits hex"),
        nonce: h["nonce"].as_i64().expect("nonce") as u32,
    }
}

#[tokio::main]
async fn main() {
    // Cookie auth for the local node (operator-provisioned; read-only use).
    let cookie = std::env::var("HOME")
        .map(|home| std::path::PathBuf::from(home).join(".cache/raptor-lite/p0-04-node/.cookie"))
        .map(|p| std::fs::read_to_string(&p).expect("cookie file readable"))
        .expect("HOME set");
    let (user, pass) = cookie.trim().split_once(':').expect("cookie is user:pass");

    // The node-RPC probe talks to the LOCAL node (JSON-RPC over POST) — a
    // dev-only client for this manual check, NOT a service endpoint. Service
    // traffic (the explorer rung) goes through rl-services' one client.
    let http = reqwest::Client::new();

    // Heights + headers from the node (rung 2 needs the exact heights —
    // the filtered ElectrumX protocol has no tx→height lookup).
    let heights = [
        ("INODEZ", INODEZ, tx_height(&http, user, pass, INODEZ).await),
        (
            "RAPTOR_LITE",
            RAPTOR_LITE,
            tx_height(&http, user, pass, RAPTOR_LITE).await,
        ),
    ];
    let mut map = BTreeMap::new();
    for (_name, _id, h) in &heights {
        if !map.contains_key(h) {
            eprintln!("fetching block header at height {h}");
            map.insert(*h, fetch_header(&http, user, pass, *h).await);
        }
    }
    let base = *map.keys().next().expect("heights");
    let tip = *map.keys().next_back().expect("heights");
    let store = NodeHeaders { base, tip, map };

    // Rung 2: live ElectrumX.
    let mut client = ElectrumClient::connect(&Endpoint::tcp(ELECTRUM_HOST, ELECTRUM_PORT))
        .await
        .expect("electrum connect");
    let anchor = CheckpointAnchor {
        height: 0,
        root: Hash256::of(&[0u8; 32]), // unused: both heights are held
    };
    let cache = Connection::open_in_memory().expect("in-memory cache");
    rl_store::migrations::apply(&cache).expect("migrate cache");

    let mut resolved: Vec<(&str, rl_core::asset_meta::Resolution)> = Vec::new();
    for (name, id, height) in &heights {
        let res = resolve(
            &cache,
            Some(&mut client),
            Some(&store),
            &anchor,
            None, // no explorer: rung 2 must carry the result
            Some(*height),
            id,
        )
        .await
        .unwrap_or_else(|e| panic!("{name}: resolve failed: {e}"));
        println!(
            "{name}: height={height} source={:?} name={} decimals={:?} unique={} reference_hash={:?}",
            res.meta.source,
            res.meta.name,
            res.meta.decimals,
            res.meta.unique,
            res.meta.reference_hash
        );
        assert!(
            !res.from_cache,
            "{name}: first resolution must not be cached"
        );
        resolved.push((*name, res));
    }
    let (inodez, inodez_res) = &resolved[0];
    let (rlt_name, rlt_res) = &resolved[1];

    // Card-mandated decimals — both `verified` from the proven payload.
    assert_eq!(*inodez, "INODEZ");
    assert_eq!(
        inodez_res.meta.source,
        MetaSource::Verified,
        "INODEZ must come back verified"
    );
    assert_eq!(inodez_res.meta.name, "INODEZ");
    assert_eq!(inodez_res.meta.decimals, Some(0), "INODEZ decimals");

    assert_eq!(*rlt_name, "RAPTOR_LITE");
    assert_eq!(
        rlt_res.meta.source,
        MetaSource::Verified,
        "RAPTOR_LITE must come back verified"
    );
    assert_eq!(rlt_res.meta.name, "RAPTOR_LITE");
    assert_eq!(rlt_res.meta.decimals, Some(8), "RAPTOR_LITE decimals");
    assert_eq!(
        rlt_res.meta.reference_hash.as_deref(),
        Some("QmWkhq4xH9FTbsHep79f61AVhJE6SNgQ2ovrhxCNxzq5BP"),
        "RAPTOR_LITE referenceHash"
    );

    // And the cache now answers the same (rung 1, no network).
    let again = resolve(
        &cache,
        Some(&mut client),
        Some(&store),
        &anchor,
        None,
        Some(heights[0].2),
        INODEZ,
    )
    .await
    .expect("cache read");
    assert!(again.from_cache, "second resolution comes from the cache");
    assert_eq!(again.meta.source, MetaSource::Verified);
    assert_eq!(again.meta.decimals, Some(0));

    println!("live check OK: both assets verified with the card's decimals");
}
