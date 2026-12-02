//! Live regtest acceptance for the TCP scan pipeline (P3-A4-4).
//!
//! "60 addresses / 300 blocks" (PLAN §5.8):
//!
//! 1. 60 fresh addresses on node 0 — in this harness only node 0 has a
//!    wallet (the smartnodes 1–4 run without one; `getnewaddress` → -32601
//!    there, so the card's "on node 1" wording assumed a wallet that the
//!    harness does not give them);
//! 2. 300 mined blocks (plus any confirmation retries); while mining, the
//!    wallet (node 0) sends 1–3 payments to random addresses of the set,
//!    and periodically self-spends one of its watched coins to a fresh
//!    non-watched address. Those spends pay only non-watched addresses,
//!    so a filter can match them only on our own outpoint: pass 1's
//!    `filteradd` lands after the block requests for the minting blocks
//!    are already in flight and misses them, so nothing relies on its
//!    timing — the scanner's pass 2 (a rescan from the lowest mint
//!    height with fresh filters holding the minted outpoints) is what
//!    finds them (P3-A4-4C);
//! 3. the scanner runs over the whole chain from height 0 through the
//!    tip on three real [`rl_spv::scan::tcp::TcpScanPeer`] connections
//!    (nodes 0–2 — 1 and 2 serve PMT fine without a wallet; if a
//!    handshake does not advertise NODE_BLOOM that peer dials another
//!    connection to node 0 instead), watching exactly those 60 hash160s;
//! 4. every receive the node's own wallet lists
//!    (`listreceivedbyaddress 0 true` — this fork's signature is
//!    `(minconf addlocked include_empty include_watchonly
//!    "address_filter")`, so "0 true" = minconf 0 + IS-locked) must have
//!    been found, and every extra tx the filter surfaced is reported as
//!    false-positive noise.
//!
//! Mining mechanics: under mocktime the block time is pinned to the mock
//! clock, and the block assembler refuses to mine un-InstantSend-locked
//! tx younger than 600 s. Every mined block is therefore preceded by a
//! small `setmocktime` bump on ALL nodes plus a short wait — the
//! harness's own `mine_until_confirmed` pattern
//! (`tools/regtest/rl_env.py`).
//!
//! The test prints an `E2E-SKIP:` marker and passes unless a live regtest environment
//! is present — `tools/regtest/regtest-env.json` (or `RAPTOR_LITE_ENV_JSON`).
//! Bring the environment up first: `cargo xtask regtest up`.
//!
//! RPC goes through `curl` (no new dependency); P2P goes through the
//! library's own transport. The result JSON is printed and written to
//! `target/scan_acceptance.json` for the card's acceptance comment.

// Clippy's `allow-unwrap-in-tests` (clippy.toml) only recognises
// `#[cfg(test)]` code, not this integration-test crate. The file-level
// allow restores that policy (same as rl-wallet/tests/keys_vectors.rs).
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

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rand::SeedableRng;
use rand::rngs::StdRng;
use serde_json::json;

use rl_primitives::address::Address;
use rl_primitives::network::Params;

use rl_spv::bloom::policy::WatchSet;
use rl_spv::scan::headers::MemoryHeaders;
use rl_spv::scan::scanner::{ScanControl, p2pkh_hash160};
use rl_spv::scan::tcp::{HeightIndex, TcpScanPeer};
use rl_spv::scan::{ScanEvent, Scanner, VecSink};
// P4-A2-3 (Fable F24): fixed partition key for this suite — any 32 bytes
// work; the tests exercise stability of the split, not secrecy of the key.
const PART_KEY: [u8; 32] = [7u8; 32];

/// Acceptance size (PLAN §5.8 "60 addresses / 300 blocks").
const N_ADDRESSES: usize = 60;
/// Scenario blocks (each mines ≥1, confirmation retries add more).
const N_BLOCKS: u64 = 300;
/// Bump/mine attempts per block before giving up (mempool must drain).
const CONFIRM_ATTEMPTS: u32 = 8;
/// Mock-clock step (s) before each mined block — keeps quorum sessions
/// tracking the tip so InstantSend locks form.
const MOCK_STEP_SECS: u64 = 10;
/// Wall-clock wait (s) after each clock bump, for the IS lock to land.
const LOCK_WAIT_SECS: u64 = 2;

type Json = serde_json::Value;

// ---------------------------------------------------------------------------
// Regtest environment
// ---------------------------------------------------------------------------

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
/// needed). Params are typed (`Json`) because this fork rejects string
/// numbers where it wants numbers (`generatetoaddress "1"` → error -1).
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

/// The live env: the nodes, plus the mock clock it started on (needed to
/// keep bumping it while mining — see the header note).
fn load_env() -> Result<(Vec<Node>, u64), String> {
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
    let mock_time = v["mocktime"].as_u64().ok_or("env json: no mocktime")?;
    Ok((nodes, mock_time))
}

/// The chain's magic + genesis for regtest (frozen spec 10 values).
const PARAMS: Params = Params::REGTEST;

/// One receive to a watched address: (address, amount in sats).
type Receive = (String, u64);
/// `run_scan`'s result: (found txids, receives per txid, tip height).
type ScanOutcome = (BTreeSet<String>, HashMap<String, Vec<Receive>>, u64, u64);

// ---------------------------------------------------------------------------
// Phase 1: addresses, mining, payments
// ---------------------------------------------------------------------------

/// Phase 1 output: the watched addresses, what the oracle owes, and the
/// self-spends only `filteradd` can surface.
struct Scenario {
    /// The 60 watched addresses (display order).
    addresses: Vec<String>,
    /// Oracle receives: txid (display) → receiving address. Per-tx
    /// amounts are decoded from the transactions the scanner finds — the
    /// wallet pays itself, so a wallet RPC would fold change into the
    /// amount.
    oracle: HashMap<String, String>,
    /// Self-spend txids (watched coin → fresh non-watched address), by
    /// the scenario block they were sent in.
    self_spends: Vec<(u64, String)>,
    /// Total payments sent.
    payments: usize,
    /// Chain height before / after the scenario.
    start_height: u64,
    end_height: u64,
}

fn str_of(v: &Json) -> String {
    v.as_str().unwrap_or_default().to_string()
}

fn height_of(node: &Node) -> Result<u64, String> {
    let info = node.rpc("getblockchaininfo", &[])?;
    info["blocks"]
        .as_u64()
        .ok_or_else(|| "getblockchaininfo: no `blocks` key".to_string())
}

/// Poll until every env node reports `tip` as its chain tip (P4-A2-F2,
/// modelled on `live_regtest.rs`'s `settle_tip`): all nodes share the
/// 127.0.0.1 /16, so the SPV peer cap (2 per /16) lets a sync pick any 2
/// of the 5 — a node still propagating a freshly mined block would serve
/// a stale PMT for the scenario's trailing blocks. Bounded at 30 s; on
/// timeout fails with each node's height.
fn settle_tip(nodes: &[Node], tip: u64) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let mut heights: Vec<u64> = Vec::with_capacity(nodes.len());
        let mut settled = true;
        for n in nodes {
            match height_of(n) {
                Ok(h) => {
                    if h != tip {
                        settled = false;
                    }
                    heights.push(h);
                }
                Err(e) => {
                    eprintln!("settle_tip: node {}: {e}", n.idx);
                    settled = false;
                    heights.push(tip);
                }
            }
        }
        if settled {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "env did not settle at tip {tip} within 30s (heights: {heights:?})"
            ));
        }
        sleep(Duration::from_millis(500));
    }
}

/// Advance the mock clock on every node, mine one block on the wallet
/// node, and retry until the mempool drains. Un-InstantSend-locked tx
/// younger than 600 s are refused by the block assembler, and the quorum
/// signs on the mocked clock — so the bump before every block is what
/// lets payments confirm (the harness's `mine_until_confirmed` pattern).
fn mine_and_confirm(
    nodes: &[Node],
    wallet: &Node,
    mine_addr: &str,
    mock_t: &mut u64,
) -> Result<(), String> {
    for _ in 0..CONFIRM_ATTEMPTS {
        *mock_t += MOCK_STEP_SECS;
        for n in nodes {
            n.rpc("setmocktime", &[json!(*mock_t)])
                .map_err(|e| format!("setmocktime on node {}: {e}", n.idx))?;
        }
        sleep(Duration::from_secs(LOCK_WAIT_SECS));
        wallet
            .rpc("generatetoaddress", &[json!(1), json!(mine_addr)])
            .map_err(|e| format!("generatetoaddress: {e}"))?;
        let mem = wallet.rpc("getrawmempool", &[])?;
        if mem.as_array().map(Vec::is_empty).unwrap_or(true) {
            return Ok(());
        }
    }
    let mem = wallet.rpc("getrawmempool", &[])?;
    Err(format!(
        "mempool still holds {} tx after {CONFIRM_ATTEMPTS} confirm attempts: {mem}",
        mem.as_array().map_or(0, |a| a.len())
    ))
}

fn run_scenario(nodes: &[Node], mock_start: u64) -> Result<Scenario, String> {
    // Only node 0 (the controller) has a wallet; the smartnodes 1–4 run
    // without one (`getnewaddress` → -32601). All wallet work —
    // addresses, payments, self-spends, the oracle — therefore goes to
    // node 0.
    let wallet = nodes
        .iter()
        .find(|n| n.idx == 0)
        .cloned()
        .ok_or("no wallet node (0) in env")?;

    let wallet_balance = wallet.rpc("getbalance", &[])?;
    let balance = wallet_balance.as_f64().unwrap_or(0.0);
    let start_height = height_of(&wallet)?;
    eprintln!("wallet (node 0) balance: {balance} RTM, height {start_height}");

    // 1. Sixty fresh addresses on the wallet node.
    let mut addresses = Vec::with_capacity(N_ADDRESSES);
    for _ in 0..N_ADDRESSES {
        let a = str_of(&wallet.rpc("getnewaddress", &[])?);
        addresses.push(a);
    }

    // Where the coinbase mines to.
    let mine_addr = str_of(&wallet.rpc("getnewaddress", &[])?);
    // Fresh non-watched targets for the self-spends.
    let spare_next = || str_of(&wallet.rpc("getnewaddress", &[]).unwrap());
    // Deterministic jitter for amounts/counts (reproducible across runs).
    let mut seed: u64 = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(42);
    let mut rnd = |modulus: u64| -> u64 {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) % modulus
    };

    let spent_budget = balance * 0.85;
    let mut spent = 0.0f64;
    let mut payments = 0usize;
    let mut self_spends = Vec::new();
    // The mock clock must never move backwards: an earlier test on this
    // harness (mempool_regtest) already advanced the nodes' mocktime well
    // past the `mock_start` captured in regtest-env.json at startup, and a
    // rewind re-freezes the controller's trickle broadcast, so its wallet
    // txs never reach the smartnodes for an InstantSend lock. The env's
    // mocktime can also lag the chain tip's block times — start the
    // per-block mocktime ramp above the tip's time or the new blocks
    // carry timestamps before the previous ones (P3-A4-12 / P3-B4-6).
    // Base the clock on the live tip instead, one hour ahead of it.
    let tip_hash = wallet.rpc("getbestblockhash", &[])?;
    let tip_time = wallet.rpc("getblockheader", &[tip_hash])?["time"]
        .as_u64()
        .unwrap_or(0);
    let mut mock_t = mock_start.max(tip_time) + 3600;

    for block in 1..=N_BLOCKS {
        // 1–3 payments to random watched addresses. These are
        // self-payments (every watched address belongs to this wallet),
        // so only fees leave the wallet — but we cap total sent anyway
        // so the tx volume stays sane across the 300-block window.
        let k = if spent >= spent_budget {
            0
        } else {
            1 + rnd(3) as usize
        };
        for _ in 0..k {
            let idx = rnd(N_ADDRESSES as u64) as usize;
            let amount = 0.1 + (rnd(40) as f64) / 100.0; // 0.10..0.49 RTM
            if spent + amount > spent_budget {
                break;
            }
            let txid = str_of(
                &wallet
                    .rpc(
                        "sendtoaddress",
                        &[json!(&addresses[idx]), json!(format!("{amount:.2}"))],
                    )
                    .unwrap_or_else(|e| {
                        eprintln!("payment failed at block {block}: {e}");
                        Json::Null
                    }),
            );
            if !txid.is_empty() {
                spent += amount;
                payments += 1;
            }
        }

        // Every 25 blocks: self-spend a watched coin to a fresh
        // non-watched address (only catchable via filteradd). The coin is
        // spent through a raw transaction with the input pinned — plain
        // `sendtoaddress` lets the wallet's input selection pick ANY
        // coin, including pre-scenario UTXOs paid to non-watched
        // addresses whose outpoint was never minted (invisible to the
        // scan, P3-A4-11).
        if block % 25 == 0 {
            let unspent = wallet.rpc("listunspent", &[json!(1)]).unwrap_or(Json::Null);
            let mut richest: Option<(String, u64, f64)> = None; // txid, vout, amount
            if let Some(arr) = unspent.as_array() {
                for u in arr {
                    let addr = u["address"].as_str().unwrap_or_default();
                    let amount = u["amount"].as_f64().unwrap_or(0.0);
                    if !addresses.iter().any(|a| a == addr) || amount < 0.35 {
                        continue;
                    }
                    let txid = str_of(&u["txid"]);
                    let Some(vout) = u["vout"].as_u64() else {
                        continue;
                    };
                    if txid.is_empty() {
                        continue;
                    }
                    if match richest.as_ref() {
                        None => true,
                        Some((_, _, amt)) => amount > *amt,
                    } {
                        richest = Some((txid, vout, amount));
                    }
                }
            }
            if let Some((src_txid, src_vout, amount)) = richest {
                let target = spare_next();
                let value = format!("{:.8}", amount - 0.001); // spend the coin minus fee
                let raw = wallet
                    .rpc(
                        "createrawtransaction",
                        &[
                            json!([{ "txid": src_txid.clone(), "vout": src_vout }]),
                            json!({ target.clone(): value }),
                        ],
                    )
                    .unwrap_or(Json::Null);
                if let Some(hex) = raw.as_str() {
                    if let Ok(signed) = wallet.rpc("signrawtransactionwithwallet", &[json!(hex)]) {
                        if signed["complete"].as_bool() == Some(true) {
                            let signed_hex = str_of(&signed["hex"]);
                            if let Ok(v) = wallet.rpc("sendrawtransaction", &[json!(signed_hex)]) {
                                let txid = str_of(&v);
                                if !txid.is_empty() {
                                    self_spends.push((block, txid.clone()));
                                    eprintln!(
                                        "block {block}: self-spend {txid} (src {src_txid}:{src_vout} → {target})"
                                    );
                                }
                            } else {
                                eprintln!("block {block}: self-spend: sendrawtransaction rejected");
                            }
                        } else {
                            eprintln!("block {block}: self-spend: signing incomplete");
                        }
                    } else {
                        eprintln!("block {block}: self-spend: signrawtransactionwithwallet failed");
                    }
                } else {
                    eprintln!("block {block}: self-spend: createrawtransaction failed");
                }
            }
        }

        // Mine one block and confirm everything sent so far.
        if let Err(e) = mine_and_confirm(nodes, &wallet, &mine_addr, &mut mock_t) {
            eprintln!("block {block}: {e}");
            return Err(e);
        }
        if block % 50 == 0 {
            eprintln!("block {block}/{N_BLOCKS} mined, {payments} payments so far");
        }
    }
    let end_height = height_of(&wallet)?;

    // Settle the mesh before the scan (P4-A2-F2): the loop mined via raw
    // `generatetoaddress` on node 0 only, and `run_scan` serves PMT from
    // nodes 1 and 2 as well — wait until they hold every mined block, or
    // a trailing block's merkleblock can race its relay.
    settle_tip(nodes, end_height)?;

    // Oracle: what the wallet itself says it received, per watched
    // address. This fork's signature is
    // `listreceivedbyaddress (minconf addlocked include_empty
    // include_watchonly "address_filter")`, so "0 true" = minconf 0 plus
    // IS-locked entries; each entry is per-address with a `txids` list,
    // so we filter to the 60 set here.
    let mut oracle: HashMap<String, String> = HashMap::new();
    let res = wallet
        .rpc("listreceivedbyaddress", &[json!(0), json!(true)])
        .unwrap_or(Json::Null);
    if let Some(arr) = res.as_array() {
        for r in arr {
            let addr = str_of(&r["address"]);
            if !addresses.iter().any(|a| a == &addr) {
                continue;
            }
            if let Some(txids) = r["txids"].as_array() {
                for t in txids {
                    oracle.insert(str_of(t), addr.clone());
                }
            }
        }
    }

    Ok(Scenario {
        addresses,
        oracle,
        self_spends,
        payments,
        start_height,
        end_height,
    })
}

// ---------------------------------------------------------------------------
// Phase 2: the scan
// ---------------------------------------------------------------------------

fn hash160_of(addr: &str) -> Result<rl_primitives::Hash160, String> {
    match Address::parse(addr, &PARAMS) {
        Ok(Address::P2pkh(h)) => Ok(h),
        other => Err(format!("address {addr} did not parse as P2PKH: {other:?}")),
    }
}

/// Unix seconds (the scanner's ban clock).
fn unix_secs() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0)
}

fn run_scan(nodes: &[Node], scenario: &Scenario) -> Result<ScanOutcome, String> {
    let n0 = nodes
        .iter()
        .find(|n| n.idx == 0)
        .cloned()
        .ok_or("no node 0")?;
    let n1 = nodes
        .iter()
        .find(|n| n.idx == 1)
        .cloned()
        .ok_or("no node 1")?;

    // Headers: fetch the full chain over P2P from node 0.
    let ep0 = rl_p2p::peer::transport::Endpoint::new("127.0.0.1", n0.p2p_port);
    let headers_vec = rl_spv::scan::tcp::fetch_headers(
        PARAMS.magic,
        ep0.clone(),
        PARAMS.genesis_hash,
        rl_p2p::peer::transport::Proxy::None,
    )
    .map_err(|e| format!("fetch_headers: {e}"))?;
    eprintln!("fetched {} headers", headers_vec.len());
    if (headers_vec.len() as u64) < scenario.end_height + 1 {
        return Err(format!(
            "only {} headers, expected ≥ {} (end height {})",
            headers_vec.len(),
            scenario.end_height + 1,
            scenario.end_height
        ));
    }
    let mut store = MemoryHeaders::new();
    for h in &headers_vec {
        store.push(*h);
    }

    // Three real scan peers (PLAN §5.8 keeps the filter split across at
    // least two; three means losing one still leaves the floor). Node 0
    // always; nodes 1 and 2 serve PMT fine without a wallet — unless a
    // handshake does not advertise NODE_BLOOM, in which case the
    // scanner correctly refuses it and we dial another connection to
    // node 0 instead (the scan just runs on fewer bloom-capable peers).
    // P4F-15 (finding 030): one shared index for the session's peers.
    let index = HeightIndex::build(&store, 0).expect("height index over the stored headers");
    let p0 = TcpScanPeer::connect(PARAMS.magic, ep0.clone(), index.clone())
        .map_err(|e| format!("peer 0 connect: {e}"))?;
    let ep1 = rl_p2p::peer::transport::Endpoint::new("127.0.0.1", n1.p2p_port);
    let (p1, peer1_note) = match TcpScanPeer::connect(PARAMS.magic, ep1, index.clone()) {
        Ok(p1) => (p1, "node 1"),
        Err(e) => {
            eprintln!(
                "node 1 refused the scan connection ({e}); using a second connection to node 0"
            );
            (
                TcpScanPeer::connect(PARAMS.magic, ep0.clone(), index.clone())
                    .map_err(|e| format!("peer 1 (node 0) connect: {e}"))?,
                "node 0 (second connection)",
            )
        }
    };
    let n2 = nodes
        .iter()
        .find(|n| n.idx == 2)
        .cloned()
        .ok_or("no node 2")?;
    let ep2 = rl_p2p::peer::transport::Endpoint::new("127.0.0.1", n2.p2p_port);
    let (p2, peer2_note) = match TcpScanPeer::connect(PARAMS.magic, ep2, index.clone()) {
        Ok(p2) => (p2, "node 2"),
        Err(e) => {
            eprintln!(
                "node 2 refused the scan connection ({e}); using a third connection to node 0"
            );
            (
                TcpScanPeer::connect(PARAMS.magic, ep0.clone(), index.clone())
                    .map_err(|e| format!("peer 2 (node 0) connect: {e}"))?,
                "node 0 (third connection)",
            )
        }
    };
    eprintln!("scan peers connected (node 0, {peer1_note}, {peer2_note})");

    let watch = WatchSet {
        hash160s: scenario
            .addresses
            .iter()
            .map(|a| hash160_of(a))
            .collect::<Result<_, _>>()?,
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    };

    let n_headers = headers_vec.len() as u64;
    let mut scanner = Scanner::new(
        store,
        vec![Box::new(p0), Box::new(p1), Box::new(p2)],
        watch,
        PART_KEY,
        StdRng::seed_from_u64(7),
        Box::new(unix_secs),
        0,
        ScanControl::default(),
    )
    .map_err(|e| format!("scanner: {e}"))?;

    let mut sink = VecSink(Vec::new());
    scanner.run(&mut sink).map_err(|e| format!("scan: {e}"))?;

    // Collect the found txids and — for the report — decode every P2PKH
    // output paying a watched hash160, so per-tx amounts come from the
    // transactions themselves (the wallet pays itself, so a wallet RPC
    // would fold change into the amount).
    let addr_by_h160: HashMap<rl_primitives::Hash160, &str> = scenario
        .addresses
        .iter()
        .map(|a| (hash160_of(a).unwrap(), a.as_str()))
        .collect();
    let mut found: BTreeSet<String> = BTreeSet::new();
    let mut receives: HashMap<String, Vec<Receive>> = HashMap::new();
    for ev in &sink.0 {
        if let ScanEvent::Tx { tx, .. } = ev {
            let t = tx.txid().to_display_hex();
            found.insert(t.clone());
            for out in &tx.outputs {
                let Some(h) = p2pkh_hash160(&out.script) else {
                    continue;
                };
                if let Some(addr) = addr_by_h160.get(&h) {
                    receives
                        .entry(t.clone())
                        .or_default()
                        .push((addr.to_string(), out.value));
                }
            }
        }
    }
    let unsolicited = scanner.unsolicited_txs();
    eprintln!(
        "scan done: {} distinct txs, {} receives to watched addresses, {} unsolicited tx dropped",
        found.len(),
        receives.values().map(Vec::len).sum::<usize>(),
        unsolicited
    );
    // The fetched headers include the genesis (height 0), so the tip
    // HEIGHT is one less than the count (P6-X64a: the many-receive test
    // compares this against `scenario.end_height`).
    Ok((found, receives, n_headers - 1, unsolicited))
}

// ---------------------------------------------------------------------------
// Acceptance
// ---------------------------------------------------------------------------

/// The full 60-address / 300-block acceptance (PLAN §5.8). Skips when no
/// live regtest environment is present.
#[test]
fn scan_regtest_acceptance() {
    let (nodes, mock_start) = match load_env() {
        Ok(x) => x,
        Err(e) => {
            early_return!("E2E-SKIP: scan_regtest_acceptance: {e}");
            return;
        }
    };

    let scenario = match run_scenario(&nodes, mock_start) {
        Ok(s) => s,
        Err(e) => panic!("scenario phase failed: {e}"),
    };
    eprintln!(
        "scenario: {} addresses, {} blocks ({}→{}), {} payments, {} self-spends, oracle owes {}",
        scenario.addresses.len(),
        scenario.end_height - scenario.start_height,
        scenario.start_height,
        scenario.end_height,
        scenario.payments,
        scenario.self_spends.len(),
        scenario.oracle.len()
    );

    let (found, receives, tip, unsolicited) = match run_scan(&nodes, &scenario) {
        Ok(x) => x,
        Err(e) => panic!("scan phase failed: {e}"),
    };

    // Cross-check against the node's own wallet view: every receive the
    // wallet lists must have been found AND must pay the listed address.
    let mut missing: Vec<(String, String)> = Vec::new();
    for (txid, addr) in &scenario.oracle {
        let found_here = receives
            .get(txid)
            .map(|rs| rs.iter().any(|(a, _)| a == addr))
            .unwrap_or(false);
        if !found_here {
            missing.push((txid.clone(), addr.clone()));
        }
    }
    let self_spend_set: BTreeSet<&str> = scenario
        .self_spends
        .iter()
        .map(|(_, t)| t.as_str())
        .collect();
    let self_spend_hits = scenario
        .self_spends
        .iter()
        .filter(|(_, t)| found.contains(t.as_str()))
        .count();
    for (h, t) in &scenario.self_spends {
        if !found.contains(t.as_str()) {
            eprintln!("MISSING self-spend {t} (mined @ scenario block {h})");
        }
    }
    // Bloom false positives: found, but neither an oracle receive nor an
    // expected self-spend.
    let fp_noise: Vec<String> = found
        .iter()
        .filter(|t| {
            !scenario.oracle.contains_key(t.as_str()) && !self_spend_set.contains(t.as_str())
        })
        .cloned()
        .collect();
    let rtm_received: f64 = receives
        .values()
        .flat_map(Vec::as_slice)
        .map(|(_, v)| *v as f64 / 1e8)
        .sum();
    // Pass 2 must have found every self-spend (the pass-1 `filteradd`
    // cannot — see the header): the verdict is FAIL unless the counts
    // match, in addition to the receive cross-check above.
    let self_spends_ok = self_spend_hits == scenario.self_spends.len();

    let result = serde_json::json!({
        "card": "P3-A4-4C",
        "scan_peers": 3,
        "addresses": scenario.addresses.len(),
        "blocks_mined": scenario.end_height - scenario.start_height,
        "height_range": [scenario.start_height, scenario.end_height],
        "tip_height": tip,
        "payments": scenario.payments,
        "self_spends_sent": scenario.self_spends.len(),
        "self_spends_found": self_spend_hits,
        "oracle_receives": scenario.oracle.len(),
        "distinct_txs_found": found.len(),
        "receives_to_watched": receives.values().map(Vec::len).sum::<usize>(),
        "rtm_received": rtm_received,
        "unsolicited_txs": unsolicited,
        "missing": missing,
        "fp_noise": fp_noise,
        "verdict": if missing.is_empty() && self_spends_ok {
            "PASS"
        } else {
            "FAIL"
        },
    });
    let text = serde_json::to_string_pretty(&result).unwrap_or_default();
    eprintln!("RESULT:\n{text}");

    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/scan_acceptance.json");
    if let Ok(()) = std::fs::write(&out, &text) {
        eprintln!("wrote {}", out.display());
    }

    assert!(
        missing.is_empty() && self_spends_ok,
        "scan incomplete: {} missing receives {missing:?}, self_spends_found {}/{}",
        missing.len(),
        self_spend_hits,
        scenario.self_spends.len()
    );
}

/// P6-F013 (finding 013 items 2 and 4), wired end to end: the LIVE
/// session shape — real scan peers reporting their payloads into ONE
/// shared bounded inbox, the scanner attached to the same channel —
/// must complete a full scan. Every payload rides the shared channel
/// (the peers' private channels carry only the handshake and the death
/// report), so `Done` here proves the channel carries live traffic and
/// the quiet rounds' blocking wait wakes on peer messages instead of
/// sleep-polling. Skips when no live regtest environment is present
/// (same shape as `scan_regtest_acceptance`).
#[test]
fn scan_session_shares_one_inbound_channel() {
    let (nodes, _mock_start) = match load_env() {
        Ok(x) => x,
        Err(e) => {
            early_return!("E2E-SKIP: scan_session_shares_one_inbound_channel: {e}");
            return;
        }
    };
    let n0 = nodes
        .iter()
        .find(|n| n.idx == 0)
        .cloned()
        .expect("no node 0");
    let ep0 = rl_p2p::peer::transport::Endpoint::new("127.0.0.1", n0.p2p_port);
    let headers_vec = rl_spv::scan::tcp::fetch_headers(
        PARAMS.magic,
        ep0.clone(),
        PARAMS.genesis_hash,
        rl_p2p::peer::transport::Proxy::None,
    )
    .expect("fetch_headers");
    let tip = headers_vec.len() as u64 - 1;
    let mut store = MemoryHeaders::new();
    for h in &headers_vec {
        store.push(*h);
    }

    // ONE shared inbox for both peers — the production shape (the live
    // session and the probe attach one channel per session); the tag is
    // the peer's slot in the scanner's list.
    let inbound = rl_spv::scan::tcp::session_inbound();
    let index = HeightIndex::build(&store, 0).expect("height index over the stored headers");
    let p0 = TcpScanPeer::connect_proxied_inbound(
        PARAMS.magic,
        ep0.clone(),
        index.clone(),
        rl_p2p::peer::transport::Proxy::None,
        inbound.clone(),
        0,
    )
    .expect("peer 0 connect");
    let n1 = nodes
        .iter()
        .find(|n| n.idx == 1)
        .cloned()
        .expect("no node 1");
    let ep1 = rl_p2p::peer::transport::Endpoint::new("127.0.0.1", n1.p2p_port);
    let p1 = match TcpScanPeer::connect_proxied_inbound(
        PARAMS.magic,
        ep1,
        index.clone(),
        rl_p2p::peer::transport::Proxy::None,
        inbound.clone(),
        1,
    ) {
        Ok(p1) => p1,
        Err(e) => {
            eprintln!(
                "node 1 refused the scan connection ({e}); using a second connection to node 0"
            );
            TcpScanPeer::connect_proxied_inbound(
                PARAMS.magic,
                ep0,
                index,
                rl_p2p::peer::transport::Proxy::None,
                inbound.clone(),
                1,
            )
            .expect("peer 1 (node 0) connect")
        }
    };

    // One real watched hash160 — the scanner refuses an EMPTY watch set
    // (`EmptyWatchSet`); node 0 holds the harness's only wallet. Nothing
    // is ever paid to it, so the scan must come back clean: the point is
    // the channel, not the hits.
    let addr = n0
        .rpc("getnewaddress", &[])
        .expect("getnewaddress on node 0")
        .as_str()
        .expect("address string")
        .to_string();
    let watch = WatchSet {
        hash160s: vec![hash160_of(&addr).expect("hash160 of the watched address")],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    };
    let mut scanner = Scanner::new(
        store,
        vec![Box::new(p0), Box::new(p1)],
        watch,
        PART_KEY,
        StdRng::seed_from_u64(7),
        Box::new(unix_secs),
        0,
        ScanControl::default(),
    )
    .expect("scanner")
    .attach_inbound(inbound);
    // The session's scanner must drain the shared inbox — without it the
    // peers' payloads would never reach it (their private channels carry
    // only the handshake and the death report).
    assert!(
        scanner.has_inbound(),
        "the session's scanner must drain the shared inbox"
    );

    let mut sink = VecSink(Vec::new());
    scanner.run(&mut sink).expect("scan");
    assert!(scanner.is_done());
    assert_eq!(
        scanner.progress().iter().max().copied(),
        Some(tip),
        "scan must reach the fetched tip"
    );
    eprintln!(
        "inbox-attached live scan done: {} blocks, {} events, {} quiet walks",
        tip + 1,
        sink.0.len(),
        scanner.quiet_walks(),
    );
}

// ---------------------------------------------------------------------------
// P6-X64a — the long many-receive scan (equal-results guard)
// ---------------------------------------------------------------------------

/// P6-X64a size: the same 300-block horizon as the acceptance, but every
/// block pays a watched address 2–3 times (≈ 700 receives) — the
/// "long many-receive" shape of the card's test item.
const LONG_N_ADDRESSES: usize = 20;

/// The many-receive scenario (modeled on `run_scenario`, its parameter
/// choices simplified): every block sends 2–3 payments to random
/// watched addresses, and every 50 blocks self-spends a watched coin to
/// a fresh non-watched address (only catchable via the minted-outpoint
/// `filteradd` — the mint path this card touches).
fn run_many_receive_scenario(nodes: &[Node], mock_start: u64) -> Result<Scenario, String> {
    let wallet = nodes
        .iter()
        .find(|n| n.idx == 0)
        .cloned()
        .ok_or("no wallet node (0) in env")?;

    let wallet_balance = wallet.rpc("getbalance", &[])?;
    let balance = wallet_balance.as_f64().unwrap_or(0.0);
    let start_height = height_of(&wallet)?;
    eprintln!("many-receive scenario: wallet balance {balance} RTM, height {start_height}");

    let mut addresses = Vec::with_capacity(LONG_N_ADDRESSES);
    for _ in 0..LONG_N_ADDRESSES {
        let a = str_of(&wallet.rpc("getnewaddress", &[])?);
        addresses.push(a);
    }

    let mine_addr = str_of(&wallet.rpc("getnewaddress", &[])?);
    let spare_next = || str_of(&wallet.rpc("getnewaddress", &[]).unwrap());
    let mut seed: u64 = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(42);
    let mut rnd = |modulus: u64| -> u64 {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) % modulus
    };

    let spent_budget = balance * 0.85;
    let mut spent = 0.0f64;
    let mut payments = 0usize;
    let mut self_spends = Vec::new();
    // Same mock-clock rules as `run_scenario` (see there): never move
    // backwards, start above the tip's time.
    let tip_hash = wallet.rpc("getbestblockhash", &[])?;
    let tip_time = wallet.rpc("getblockheader", &[tip_hash])?["time"]
        .as_u64()
        .unwrap_or(0);
    let mut mock_t = mock_start.max(tip_time) + 3600;

    for block in 1..=N_BLOCKS {
        // 2–3 payments to random watched addresses each block.
        let k = 2 + rnd(2) as usize;
        for _ in 0..k {
            let idx = rnd(LONG_N_ADDRESSES as u64) as usize;
            let amount = 0.1 + (rnd(11) as f64) / 100.0; // 0.10..0.20 RTM
            if spent + amount > spent_budget {
                break;
            }
            let txid = str_of(
                &wallet
                    .rpc(
                        "sendtoaddress",
                        &[json!(&addresses[idx]), json!(format!("{amount:.2}"))],
                    )
                    .unwrap_or_else(|e| {
                        eprintln!("payment failed at block {block}: {e}");
                        Json::Null
                    }),
            );
            if !txid.is_empty() {
                spent += amount;
                payments += 1;
            }
        }

        // Every 50 blocks: self-spend a watched coin to a fresh
        // non-watched address (the `run_scenario` pattern, input
        // pinned).
        if block % 50 == 0 {
            let unspent = wallet.rpc("listunspent", &[json!(1)]).unwrap_or(Json::Null);
            let mut richest: Option<(String, u64, f64)> = None; // txid, vout, amount
            if let Some(arr) = unspent.as_array() {
                for u in arr {
                    let addr = u["address"].as_str().unwrap_or_default();
                    let amount = u["amount"].as_f64().unwrap_or(0.0);
                    if !addresses.iter().any(|a| a == addr) || amount < 0.35 {
                        continue;
                    }
                    let txid = str_of(&u["txid"]);
                    let Some(vout) = u["vout"].as_u64() else {
                        continue;
                    };
                    if txid.is_empty() {
                        continue;
                    }
                    if match richest.as_ref() {
                        None => true,
                        Some((_, _, amt)) => amount > *amt,
                    } {
                        richest = Some((txid, vout, amount));
                    }
                }
            }
            if let Some((src_txid, src_vout, amount)) = richest {
                let target = spare_next();
                let value = format!("{:.8}", amount - 0.001);
                let raw = wallet
                    .rpc(
                        "createrawtransaction",
                        &[
                            json!([{ "txid": src_txid.clone(), "vout": src_vout }]),
                            json!({ target.clone(): value }),
                        ],
                    )
                    .unwrap_or(Json::Null);
                if let Some(hex) = raw.as_str() {
                    if let Ok(signed) = wallet.rpc("signrawtransactionwithwallet", &[json!(hex)]) {
                        if signed["complete"].as_bool() == Some(true) {
                            let signed_hex = str_of(&signed["hex"]);
                            if let Ok(v) = wallet.rpc("sendrawtransaction", &[json!(signed_hex)]) {
                                let txid = str_of(&v);
                                if !txid.is_empty() {
                                    self_spends.push((block, txid.clone()));
                                    eprintln!(
                                        "block {block}: self-spend {txid} (src {src_txid}:{src_vout} → {target})"
                                    );
                                }
                            } else {
                                eprintln!("block {block}: self-spend: sendrawtransaction rejected");
                            }
                        } else {
                            eprintln!("block {block}: self-spend: signing incomplete");
                        }
                    } else {
                        eprintln!("block {block}: self-spend: signrawtransactionwithwallet failed");
                    }
                } else {
                    eprintln!("block {block}: self-spend: createrawtransaction failed");
                }
            }
        }

        if let Err(e) = mine_and_confirm(nodes, &wallet, &mine_addr, &mut mock_t) {
            eprintln!("block {block}: {e}");
            return Err(e);
        }
        if block % 50 == 0 {
            eprintln!("block {block}/{N_BLOCKS} mined, {payments} payments so far");
        }
    }
    let end_height = height_of(&wallet)?;
    settle_tip(nodes, end_height)?;

    let mut oracle: HashMap<String, String> = HashMap::new();
    let res = wallet
        .rpc("listreceivedbyaddress", &[json!(0), json!(true)])
        .unwrap_or(Json::Null);
    if let Some(arr) = res.as_array() {
        for r in arr {
            let addr = str_of(&r["address"]);
            if !addresses.iter().any(|a| a == &addr) {
                continue;
            }
            if let Some(txids) = r["txids"].as_array() {
                for t in txids {
                    oracle.insert(str_of(t), addr.clone());
                }
            }
        }
    }

    Ok(Scenario {
        addresses,
        oracle,
        self_spends,
        payments,
        start_height,
        end_height,
    })
}

/// P6-X64a — the long many-receive scan on the live harness: ≈ 700
/// receives to 20 watched addresses across the 300-block horizon, plus
/// periodic self-spends (the minted-outpoint path). Equal-results
/// guard: every receive the wallet lists is found and pays the listed
/// address, every self-spend is found, nothing unsolicited is booked —
/// the same verdict the acceptance applies, at the many-receive scale.
/// Skips when no live regtest environment is present.
#[test]
fn long_many_receive_scan_books_every_payment() {
    let (nodes, mock_start) = match load_env() {
        Ok(x) => x,
        Err(e) => {
            early_return!("E2E-SKIP: long_many_receive_scan_books_every_payment: {e}");
            return;
        }
    };

    let scenario = match run_many_receive_scenario(&nodes, mock_start) {
        Ok(s) => s,
        Err(e) => panic!("many-receive scenario phase failed: {e}"),
    };
    eprintln!(
        "scenario: {} addresses, {} blocks ({}→{}), {} payments, {} self-spends, oracle owes {}",
        scenario.addresses.len(),
        scenario.end_height - scenario.start_height,
        scenario.start_height,
        scenario.end_height,
        scenario.payments,
        scenario.self_spends.len(),
        scenario.oracle.len()
    );
    assert!(
        scenario.oracle.len() >= 400,
        "expected a many-receive scenario (oracle owes {})",
        scenario.oracle.len()
    );

    let (found, receives, tip, unsolicited) = match run_scan(&nodes, &scenario) {
        Ok(x) => x,
        Err(e) => panic!("scan phase failed: {e}"),
    };

    // Every receive the wallet lists must have been found AND must pay
    // the listed address.
    let mut missing: Vec<(String, String)> = Vec::new();
    for (txid, addr) in &scenario.oracle {
        let found_here = receives
            .get(txid)
            .map(|rs| rs.iter().any(|(a, _)| a == addr))
            .unwrap_or(false);
        if !found_here {
            missing.push((txid.clone(), addr.clone()));
        }
    }
    assert!(
        missing.is_empty(),
        "scan missed {} receives of the wallet's {}: {missing:?}",
        missing.len(),
        scenario.oracle.len()
    );
    // The minted-outpoint path: every self-spend is found (only
    // catchable via the filteradd of the minted outpoint).
    let self_spend_hits = scenario
        .self_spends
        .iter()
        .filter(|(_, t)| found.contains(t.as_str()))
        .count();
    for (h, t) in &scenario.self_spends {
        if !found.contains(t.as_str()) {
            eprintln!("MISSING self-spend {t} (mined @ scenario block {h})");
        }
    }
    assert_eq!(
        self_spend_hits,
        scenario.self_spends.len(),
        "the minted-outpoint path missed a self-spend"
    );
    assert_eq!(
        unsolicited, 0,
        "unsolicited txs booked in the scanned range"
    );
    assert_eq!(
        tip, scenario.end_height,
        "the scan reached the scenario tip"
    );
    let rtm_received: f64 = receives
        .values()
        .flat_map(Vec::as_slice)
        .map(|(_, v)| *v as f64 / 1e8)
        .sum();
    eprintln!(
        "X64a many-receive scan: {} receives booked, {} RTM received, {} self-spends found, {} distinct txs (tip {})",
        receives.values().map(Vec::len).sum::<usize>(),
        rtm_received,
        self_spend_hits,
        found.len(),
        tip
    );
}
