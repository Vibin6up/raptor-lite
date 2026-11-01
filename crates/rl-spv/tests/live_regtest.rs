//! Live regtest acceptance for the live side (P3-B4-6, PLAN §5.2 steps
//! 3–6): [`rl_spv::live::LiveNet`] against the harness cluster.
//!
//! One [`LiveNet`] over a fresh temp chain directory, endpoints = every
//! harness node. The assertions, in startup order:
//!
//! 1. `headers` reaches the node's tip (a second call on the same dir
//!    adds nothing — the resume point is the store's tip, so a caught-up
//!    store is a single no-op pass);
//! 2. `sml` returns at least `tip − 8` (`FINALITY_DELAY`);
//! 3. `sporks` stores spork 2;
//! 4. `chainlock` reports `live: true` in the harness default env
//!    (full mode: quorums form and chainlock the tip);
//! 5. `scan` finds a wallet-node payment to a watched address (start =
//!    the pre-payment tip; the store re-syncs to the payment's block
//!    first), and a start above the tip returns no events.
//!
//! The test SKIPS (passes with a note) unless a live regtest environment
//! is present — bring it up first: `cargo xtask regtest up`.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use rl_primitives::address::Address as PrimAddress;
use rl_primitives::network::{Chain, Params as PrimParams};
use rl_primitives::tx::Txid;
use rl_spv::bloom::policy::WatchSet;
use rl_spv::live::LiveNet;
use rl_spv::scan::scanner::ScanEvent;
use rl_spv::store::Store;
use serde_json::json;

type Json = serde_json::Value;

/// Mock-clock step (s) and confirmation attempts for the scan payment —
/// same values as `scan_regtest.rs` (the block assembler refuses
/// un-InstantSend-locked tx younger than 600 s, and quorums sign on the
/// mocked clock).
const SCAN_MOCK_STEP_SECS: u64 = 10;
const SCAN_LOCK_WAIT_SECS: u64 = 2;
const SCAN_CONFIRM_ATTEMPTS: u32 = 8;

// ---------------------------------------------------------------------------
// Regtest environment (the `scan_regtest.rs` pattern)
// ---------------------------------------------------------------------------

/// The env json path: `RAPTOR_LITE_ENV_JSON` or the harness default.
fn env_json_path() -> PathBuf {
    if let Ok(p) = std::env::var("RAPTOR_LITE_ENV_JSON") {
        return Path::new(&p).to_path_buf();
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tools")
        .join("regtest")
        .join("regtest-env.json")
        .to_path_buf()
}

/// One JSON-RPC call to a regtest node via `curl` (no HTTP dependency
/// needed).
fn rpc(port: u16, user: &str, pass: &str, method: &str, params: &[Json]) -> Result<Json, String> {
    let body = serde_json::json!({
        "jsonrpc": "1.0",
        "id": 1,
        "method": method,
        "params": params,
    })
    .to_string();
    let out = Command::new("curl")
        .arg("-sS")
        .arg("--max-time")
        .arg("120")
        .arg("--user")
        .arg(format!("{user}:{pass}"))
        .arg("-H")
        .arg("Content-Type: application/json")
        .arg("-d")
        .arg(&body)
        .arg(format!("http://127.0.0.1:{port}/"))
        .output()
        .map_err(|e| format!("spawn curl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "curl failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let v: Json = serde_json::from_slice(&out.stdout).map_err(|e| {
        format!(
            "parse rpc reply: {e}: {}",
            String::from_utf8_lossy(&out.stdout)
        )
    })?;
    if let Some(err) = v.get("error")
        && !err.is_null()
    {
        return Err(format!("{method} rpc error: {err}"));
    }
    Ok(v["result"].clone())
}

/// A node entry from the env json.
#[derive(Clone)]
struct Node {
    idx: usize,
    p2p_port: u16,
    rpc_port: u16,
    rpc_user: String,
    rpc_password: String,
}

impl Node {
    fn rpc(&self, method: &str, params: &[Json]) -> Result<Json, String> {
        rpc(
            self.rpc_port,
            &self.rpc_user,
            &self.rpc_password,
            method,
            params,
        )
    }
}

fn load_env() -> Result<Vec<Node>, String> {
    let path = env_json_path();
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("no regtest env ({path:?}): {e} — run `cargo xtask regtest up`"))?;
    let v: Json = serde_json::from_str(&text).map_err(|e| format!("bad env json: {e}"))?;
    let mut nodes = Vec::new();
    for n in v["nodes"].as_array().ok_or("env json: no nodes")? {
        nodes.push(Node {
            idx: n["idx"].as_u64().unwrap_or(0) as usize,
            p2p_port: n["p2p_port"].as_u64().ok_or("env json: p2p_port")? as u16,
            rpc_port: n["rpc_port"].as_u64().ok_or("env json: rpc_port")? as u16,
            rpc_user: n["rpc_user"].as_str().unwrap_or_default().to_string(),
            rpc_password: n["rpc_password"].as_str().unwrap_or_default().to_string(),
        });
    }
    nodes.sort_by_key(|n| n.idx);
    Ok(nodes)
}

fn skip_if_no_env() -> Option<Vec<Node>> {
    let nodes = match load_env() {
        Ok(n) => n,
        Err(e) => {
            eprintln!("SKIPPED: {e}");
            return None;
        }
    };
    // The env file existing does not mean the cluster is up: a dead node
    // would fail the whole suite, so probe node 0 and skip when it is down.
    if let Err(e) = height_of(&nodes[0]) {
        eprintln!("SKIPPED: node 0 not reachable: {e}");
        return None;
    }
    Some(nodes)
}

fn height_of(node: &Node) -> Result<u64, String> {
    let info = node.rpc("getblockchaininfo", &[])?;
    info["blocks"]
        .as_u64()
        .ok_or_else(|| "getblockchaininfo: no `blocks` key".to_string())
}

/// The JSON result as a string (rpc addresses, txids, hashes).
fn str_of(v: &Json) -> String {
    v.as_str().unwrap_or_default().to_string()
}

fn fresh_dir() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!("rl-live-net-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

// ---------------------------------------------------------------------------
// The test
// ---------------------------------------------------------------------------

#[test]
fn live_phases_regtest() {
    let Some(nodes) = skip_if_no_env() else {
        return;
    };
    let dir = fresh_dir();
    let endpoints: Vec<(String, u16)> = nodes
        .iter()
        .map(|n| ("127.0.0.1".to_string(), n.p2p_port))
        .collect();

    let net = LiveNet::new(Chain::Regtest, &dir, endpoints)
        .unwrap_or_else(|e| panic!("LiveNet::new: {e}"));

    // ---- 1. headers reach the node's tip --------------------------------
    let node_tip = height_of(&nodes[0]).unwrap_or_else(|e| panic!("oracle getblockcount: {e}"));
    let tip1 = net.headers().unwrap_or_else(|e| panic!("headers: {e}"));
    assert_eq!(
        tip1.height, node_tip,
        "headers must reach the node's tip (node {node_tip}, synced {})",
        tip1.height
    );
    assert_eq!(
        tip1.pow_verified_through, tip1.height,
        "the committed prefix is sync-gated through the tip"
    );
    assert!(tip1.forked_at.is_none(), "forked_at is B4-10's");

    // A second call on the same dir adds nothing: the resume point is the
    // store's tip, so a caught-up store is a single no-op pass.
    let dat_before = std::fs::metadata(dir.join("headers.dat"))
        .map(|m| m.len())
        .unwrap_or(0);
    let tip2 = net
        .headers()
        .unwrap_or_else(|e| panic!("headers (second call): {e}"));
    assert_eq!(
        tip2.height, tip1.height,
        "second headers() call must not advance the tip"
    );
    let dat_after = std::fs::metadata(dir.join("headers.dat"))
        .map(|m| m.len())
        .unwrap_or(0);
    assert_eq!(
        dat_before, dat_after,
        "second headers() call must store nothing new"
    );

    // ---- 2. sml: at least tip − 8 ---------------------------------------
    let sml_h = net.sml(tip1.height).unwrap_or_else(|e| panic!("sml: {e}"));
    assert!(
        sml_h >= tip1.height.saturating_sub(rl_spv::sml::FINALITY_DELAY),
        "sml returned {sml_h}, expected at least {} (tip {} − 8)",
        tip1.height.saturating_sub(rl_spv::sml::FINALITY_DELAY),
        tip1.height
    );

    // ---- 3. sporks: spork 2 stored --------------------------------------
    net.sporks().unwrap_or_else(|e| panic!("sporks: {e}"));
    let mut store = Store::open(&dir).unwrap_or_else(|e| panic!("reopen store: {e}"));
    // Core spork.h:37 — SPORK_2_INSTANTSEND_ENABLED = 10001 (the harness
    // default leaves it on); ids are in the 10000-range, not 1..N.
    const SPORK_2_INSTANTSEND: i32 = 10001;
    let spork2 = rl_spv::sporks::stored_value(store.db(), SPORK_2_INSTANTSEND)
        .unwrap_or_else(|e| panic!("stored_value({SPORK_2_INSTANTSEND}): {e}"));
    assert!(
        spork2.is_some(),
        "spork 2 must be stored after the spork phase"
    );
    store.close().unwrap();

    // ---- 4. chainlock: live in the harness default ----------------------
    let lock = net
        .chainlock(tip1.height)
        .unwrap_or_else(|e| panic!("chainlock: {e}"));
    assert!(
        lock.height.is_some(),
        "harness default env chainlocks the tip — a clsig must exist"
    );
    assert!(
        lock.live,
        "chainlock must report live: true in the harness default"
    );

    // ---- 5. scan: a node payment to a watched address ------------------
    // Node 0 is the only wallet node (`getnewaddress` fails on the rest),
    // so the payment goes through it. The watch set is that node's fresh
    // address; the scan starts where the tip was before the payment.
    let wallet = nodes
        .iter()
        .find(|n| n.idx == 0)
        .cloned()
        .unwrap_or_else(|| panic!("no wallet node (0) in env"));
    let watched = str_of(
        &wallet
            .rpc("getnewaddress", &[])
            .unwrap_or_else(|e| panic!("getnewaddress: {e}")),
    );
    let hash = match PrimAddress::parse(&watched, &PrimParams::REGTEST)
        .unwrap_or_else(|e| panic!("address parse {watched}: {e}"))
    {
        PrimAddress::P2pkh(h) => h,
        other => panic!("expected a P2PKH address, got {other:?}"),
    };
    let watch = WatchSet {
        hash160s: vec![hash],
        outpoints: Vec::new(),
    };

    let start = tip1.height;
    let paid_txid = Txid::from_display_hex(&str_of(
        &wallet
            .rpc("sendtoaddress", &[json!(&watched), json!("0.5")])
            .unwrap_or_else(|e| panic!("sendtoaddress: {e}")),
    ))
    .unwrap_or_else(|e| panic!("txid hex: {e}"));

    // Confirm the payment: bump the mock clock on every node before each
    // block (the `mine_until_confirmed` pattern from `scan_regtest.rs`),
    // retrying until the mempool drains.
    let mine_addr = str_of(
        &wallet
            .rpc("getnewaddress", &[])
            .unwrap_or_else(|e| panic!("getnewaddress (coinbase): {e}")),
    );
    let tip_time = wallet
        .rpc(
            "getblockheader",
            &[json!(str_of(
                &wallet
                    .rpc("getbestblockhash", &[])
                    .unwrap_or_else(|e| panic!("getbestblockhash: {e}"))
            ))],
        )
        .unwrap_or_else(|e| panic!("getblockheader: {e}"))["time"]
        .as_u64()
        .unwrap_or(0);
    let mut mock_t = tip_time + 3600;
    for _ in 0..SCAN_CONFIRM_ATTEMPTS {
        mock_t += SCAN_MOCK_STEP_SECS;
        for n in &nodes {
            n.rpc("setmocktime", &[json!(mock_t)])
                .unwrap_or_else(|e| panic!("setmocktime on node {}: {e}", n.idx));
        }
        std::thread::sleep(Duration::from_secs(SCAN_LOCK_WAIT_SECS));
        wallet
            .rpc("generatetoaddress", &[json!(1), json!(&mine_addr)])
            .unwrap_or_else(|e| panic!("generatetoaddress: {e}"));
        let mem = wallet
            .rpc("getrawmempool", &[])
            .unwrap_or_else(|e| panic!("getrawmempool: {e}"));
        if mem.as_array().map(Vec::is_empty).unwrap_or(true) {
            break;
        }
    }
    let tx_info = wallet
        .rpc("gettransaction", &[json!(paid_txid.to_display_hex())])
        .unwrap_or_else(|e| panic!("gettransaction: {e}"));
    assert!(
        tx_info["confirmations"].as_u64().unwrap_or(0) >= 1,
        "the payment must confirm before the scan (info: {tx_info})"
    );

    // The store must reach the payment's block before the scan: re-sync
    // headers (resume point is the store tip, so only new blocks land).
    let tip2 = net
        .headers()
        .unwrap_or_else(|e| panic!("headers (post-payment): {e}"));
    assert!(
        tip2.height > start,
        "the payment must have confirmed in a new block (tip {} → {})",
        start,
        tip2.height
    );

    let scan = net
        .scan(&watch, start)
        .unwrap_or_else(|e| panic!("scan: {e}"));
    let found: Vec<Txid> = scan
        .events
        .iter()
        .filter_map(|ev| match ev {
            ScanEvent::Tx { tx, .. } => Some(tx.txid()),
            _ => None,
        })
        .collect();
    assert!(
        found.contains(&paid_txid),
        "scan from {start} must find the payment to the watched address (found {} txs)",
        found.len()
    );
    assert!(
        scan.scanned >= tip2.height,
        "scanned {} must reach the chain tip {}",
        scan.scanned,
        tip2.height
    );

    // A start above the tip returns at once with no events.
    let beyond = net
        .scan(&watch, tip2.height + 1000)
        .unwrap_or_else(|e| panic!("scan (above tip): {e}"));
    assert!(
        beyond.events.is_empty(),
        "a start above the tip must yield no events"
    );
    assert_eq!(beyond.scanned, tip2.height, "the report clamps to the tip");

    let _ = std::fs::remove_dir_all(&dir);
    println!(
        "live phases ok: tip {} (sml {}, spork2 {:?}, cl {:?} live {}), scan found {}/{} tx from {start} (paid {})",
        tip1.height,
        sml_h,
        spork2,
        lock.height,
        lock.live,
        found.len(),
        scan.events.len(),
        paid_txid.to_display_hex()
    );
}
