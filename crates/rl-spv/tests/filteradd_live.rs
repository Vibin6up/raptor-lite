//! P3-A4-4D live acceptance: `filteradd` matches Core.
//!
//! Live effect on a regtest smartnode (skips, like `scan_regtest`, when
//! the env is down):
//!
//! 1. Connect a scan peer to a `role: smartnode` node and `filterload` a
//!    filter that matches nothing.
//! 2. `getdata` a known block H as a filtered block: the merkleblock
//!    arrives and NO matching tx is delivered (no match).
//! 3. `filteradd` that block's known tx output hash160 (one element per
//!    frame — Core's handler inserts a single `vector<unsigned char>`),
//!    wait for a ping/pong round trip so the node has processed it, and
//!    `getdata` the same block again: the tx now matches and arrives.
//!    That proves Core inserted what we sent — with the old
//!    count-prefixed framing it inserted only the first length byte.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

/// P6-V42 (finding 070 item 5): an early return's marker goes straight to
/// stderr, past libtest's output capture, so a plain `cargo test` shows what
/// did not run (`eprintln!` output of a passing test is swallowed). The gates
/// run `--nocapture` and see the same line either way.
macro_rules! early_return {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), $($arg)*);
    }};
}

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use rl_p2p::peer::transport::{Endpoint, Proxy};
use rl_primitives::hash::Hash256;
use rl_primitives::network::Params;
use rl_spv::bloom::BloomFilter;
use rl_spv::scan::headers::MemoryHeaders;
use rl_spv::scan::peer::{ScanMessage, ScanPeer};
use rl_spv::scan::tcp::{HeightIndex, TcpScanPeer};
use serde_json::Value as Json;

/// The chain's magic + genesis for regtest (frozen spec 10 values).
const PARAMS: Params = Params::REGTEST;
/// The worker's ping tick is 10 s; 15 s guarantees at least one
/// ping/pong round trip after `filteradd`.
const PING_SYNC_SECS: u64 = 15;
/// Per-phase drain window: the node answers getdata immediately, so this
/// also bounds how long a tx would take to arrive if it were going to.
const DRAIN_SECS: u64 = 12;

/// The env json path: `RAPTOR_LITE_ENV_JSON` or the harness default.
fn env_json_path() -> std::path::PathBuf {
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

/// A node entry from the env json (only the fields this test needs).
#[derive(Clone)]
struct Node {
    idx: usize,
    role: String,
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

fn load_nodes() -> Option<Vec<Node>> {
    let path = env_json_path();
    let text = std::fs::read_to_string(&path).ok()?;
    let v: Json = serde_json::from_str(&text).ok()?;
    let mut nodes = Vec::new();
    for n in v["nodes"].as_array()? {
        nodes.push(Node {
            idx: n["idx"].as_u64().unwrap_or(0) as usize,
            role: n["role"].as_str().unwrap_or_default().to_string(),
            p2p_port: n["p2p_port"].as_u64()? as u16,
            rpc_port: n["rpc_port"].as_u64()? as u16,
            rpc_user: n["rpc_user"].as_str().unwrap_or_default().to_string(),
            rpc_password: n["rpc_password"].as_str().unwrap_or_default().to_string(),
        });
    }
    nodes.sort_by_key(|n| n.idx);
    Some(nodes)
}

/// Drain `secs` of messages from the peer: (merkleblock headers, txids in
/// display hex, notfound hashes in display hex).
fn drain(peer: &mut TcpScanPeer, secs: u64) -> (Vec<[u8; 80]>, Vec<String>, Vec<String>) {
    let mut mb_headers = Vec::new();
    let mut txids = Vec::new();
    let mut notfound = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        while let Some(m) = peer.next_message() {
            match m {
                ScanMessage::MerkleBlock(mb) => mb_headers.push(mb.header),
                ScanMessage::Tx(t) => txids.push(t.txid().to_display_hex()),
                // P6-X162: the TCP peer reports a received tx with the id it
                // hashed from the frame's bytes; on live Core data that id
                // must equal the re-serialised txid.
                ScanMessage::TxWithId { tx, txid } => {
                    assert_eq!(txid, tx.txid(), "TxWithId: the frame hash is the txid");
                    txids.push(txid.to_display_hex());
                }
                ScanMessage::NotFound(h) => notfound.push(h.to_display_hex()),
                // inv / islock frames (PLAN §5.9, P3-A5-2): the mempool
                // watcher's surface — not consumed by this test.
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    (mb_headers, txids, notfound)
}

/// Walk the block's txs (non-coinbase first) for a P2PKH output; return
/// (txid, 20-byte hash160 of the scriptPubKey push).
fn find_p2pkh_output(node: &Node, txids: &[String]) -> Option<(String, Vec<u8>)> {
    if txids.is_empty() {
        return None;
    }
    let order: Vec<usize> = {
        let mut v: Vec<usize> = (1..txids.len()).collect();
        v.push(0); // coinbase last
        v
    };
    for i in order {
        let txid = &txids[i];
        let tx = node
            .rpc(
                "getrawtransaction",
                &[serde_json::json!(txid), serde_json::json!(true)],
            )
            .ok()?;
        for vout in tx["vout"].as_array()? {
            let hex = vout["scriptPubKey"]["hex"].as_str()?;
            // P2PKH: OP_DUP OP_HASH160 PUSH20 <20 bytes> OP_EQUALVERIFY OP_CHECKSIG
            // = 25 bytes = 50 hex chars.
            if hex.len() == 50 && hex.starts_with("76a914") {
                let mut h160 = Vec::with_capacity(20);
                for c in (6..46).step_by(2) {
                    h160.push(u8::from_str_radix(&hex[c..c + 2], 16).ok()?);
                }
                return Some((txid.clone(), h160));
            }
        }
    }
    None
}

#[test]
fn filteradd_live_effect() {
    let nodes = match load_nodes() {
        Some(n) => n,
        None => {
            early_return!(
                "E2E-SKIP: filteradd_live_effect: no regtest env (run `cargo xtask regtest up`)"
            );
            return;
        }
    };
    let Some(node) = nodes.iter().find(|n| n.role == "smartnode") else {
        early_return!("E2E-SKIP: filteradd_live_effect: env has no role:smartnode node");
        return;
    };

    let height: u64 = node
        .rpc("getblockcount", &[])
        .ok()
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    if height == 0 {
        early_return!("E2E-SKIP: filteradd_live_effect: node unreachable");
        return;
    }
    let block_hash = node
        .rpc("getblockhash", &[height.into()])
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default();

    // A known tx in that block with a P2PKH output.
    let block = match node.rpc(
        "getblock",
        &[block_hash.clone().into(), serde_json::json!(2)],
    ) {
        Ok(b) => b,
        Err(e) => {
            early_return!("E2E-SKIP: filteradd_live_effect: getblock: {e}");
            return;
        }
    };
    let txids: Vec<String> = block["tx"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|t| t["txid"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let (known_txid, hash160) = match find_p2pkh_output(node, &txids) {
        Some(x) => x,
        None => {
            early_return!("E2E-SKIP: filteradd_live_effect: no P2PKH output in block {height}");
            return;
        }
    };
    eprintln!(
        "block {height} ({block_hash}): tx {known_txid}, hash160 {:02x?}",
        hash160
    );

    // Headers over P2P (the established pattern), then connect to the
    // smartnode.
    let ep = Endpoint::new("127.0.0.1", node.p2p_port);
    let headers_vec = match rl_spv::scan::tcp::fetch_headers(
        PARAMS.magic,
        ep.clone(),
        PARAMS.genesis_hash,
        Proxy::None,
    ) {
        Ok(h) => h,
        Err(e) => {
            early_return!("E2E-SKIP: filteradd_live_effect: fetch_headers: {e}");
            return;
        }
    };
    if (headers_vec.len() as u64) < height + 1 {
        early_return!(
            "E2E-SKIP: filteradd_live_effect: only {} headers, tip {height}",
            headers_vec.len()
        );
        return;
    }
    let mut store = MemoryHeaders::new();
    for h in &headers_vec {
        store.push(*h);
    }
    // P4F-15 (finding 030): the session's shared height index.
    let index = HeightIndex::build(&store, 0).expect("height index over the stored headers");
    let mut peer = match TcpScanPeer::connect(PARAMS.magic, ep, index) {
        Ok(p) => p,
        Err(e) => {
            early_return!("E2E-SKIP: filteradd_live_effect: connect: {e}");
            return;
        }
    };
    eprintln!("connected to smartnode p2p {}:{}", node.idx, node.p2p_port);

    // Phase 1: an empty filter matches nothing → no tx for block H.
    let filter = BloomFilter::new(1, 0.000001, 0x0102_0304, 0);
    if let Err(e) = peer.load_filter(&filter) {
        panic!("filterload rejected: {e}");
    }
    peer.request_filtered_blocks(&[height])
        .unwrap_or_else(|e| panic!("getdata block {height}: {e}"));
    let (mb1, tx1, nf1) = drain(&mut peer, DRAIN_SECS);
    assert!(
        !mb1.is_empty(),
        "phase 1: no merkleblock arrived for block {height}"
    );
    assert!(
        tx1.is_empty(),
        "phase 1: empty filter must not match — txs arrived: {tx1:?} (notfound: {nf1:?})"
    );
    // The merkleblock is for our block: its header hashes to block_hash.
    let matched_header = mb1
        .iter()
        .find(|h| Hash256::of(h.as_ref()).to_display_hex() == block_hash)
        .copied();
    assert!(
        matched_header.is_some(),
        "phase 1: merkleblock header does not hash to {block_hash} ({mb1:?} headers seen)"
    );
    eprintln!("phase 1: merkleblock for block {height} arrived, zero matching txs — no match ✓");

    // Phase 2: filteradd the hash160, wait for a ping/pong round trip,
    // getdata the same block again → the tx now matches and arrives.
    peer.add_elements(&[hash160])
        .unwrap_or_else(|e| panic!("filteradd: {e}"));
    eprintln!(
        "filteradd sent (1 element, one frame); waiting {PING_SYNC_SECS} s for ping/pong sync"
    );
    std::thread::sleep(Duration::from_secs(PING_SYNC_SECS));
    peer.request_filtered_blocks(&[height])
        .unwrap_or_else(|e| panic!("getdata block {height} (again): {e}"));
    let (mb2, tx2, nf2) = drain(&mut peer, DRAIN_SECS);
    let matched2 = mb2
        .iter()
        .any(|h| Hash256::of(h.as_ref()).to_display_hex() == block_hash);
    assert!(
        matched2,
        "phase 2: no merkleblock for block {height} ({mb2:?} headers seen)"
    );
    assert!(
        tx2.iter().any(|t| t.eq_ignore_ascii_case(&known_txid)),
        "phase 2: the filtered block must now deliver tx {known_txid}; got {tx2:?} (notfound: {nf2:?})"
    );
    eprintln!("phase 2: block {height} now matches — tx {known_txid} delivered ✓");
    eprintln!("filteradd matches Core: Core inserted the element we sent");
}
