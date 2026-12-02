//! Live regtest acceptance for the mempool watcher + InstantSend live mode
//! (P3-A5-2; PLAN §5.9).
//!
//! Both runs need the live regtest environment (`tools/regtest/regtest-env.json`;
//! `RAPTOR_LITE_ENV_JSON` overrides the path). The gate runs with it up; a
//! manual run of just this binary brings it up first and leaves it up.
//!
//! **(a) `mempool_watcher_instant_lock`** — default (full) mode, spork 2
//! ACTIVE: a fresh watched address is paid from the faucet. After
//! `filterload` the watcher sends `mempool` to a smartnode peer; the tx is
//! seen unconfirmed from that one peer, then the deterministic `isdlock`
//! arrives, passes the A5-1 verification, and the tx is reported "Instant"
//! (state `Instant`, a `Locked` event). Mining one block afterwards, its
//! merkleblock marks the tx mined (state `Mined`, a `Gone` event).
//!
//! **(b) `mempool_watcher_no_lock_mode_mainnet`** — after
//! `regtest mode mainnet`, spork 2 INACTIVE: InstantSend is off and nothing
//! waits. The same payment goes from `Unverified` (one peer) to `Verified`
//! (a second distinct peer relayed it) to `Mined` — no lock is ever formed,
//! verified, or waited for; the run asserts no `Locked` event and no
//! "Instant" state was observed. Restores `mode full`, mines one block and
//! waits for its ChainLock so later cards see a live-chainlock env.
//!
//! An `inv` is only an announcement: the watcher `getdata`s every txid and
//! lock hash (deduplicated per peer) and verifies the payload before it
//! changes state — a lock by the A5-1 checker, a block match by its PMT
//! (Core answers typed getdatas at net_processing.cpp:1859/:1867, and
//! relays lock invs filter-relevant via the tx at
//! quorums_instantsend.cpp:1086). "Instant" appears ONLY when a verified
//! lock arrives — the same rule as ChainLocks live mode.
//!
//! RPC goes through `curl` (no new dependency); P2P goes through the
//! library's own transport. The result JSON is printed and written to
//! `mempool_acceptance.json` in the cargo build dir (`target/` by default)
//! for the card's acceptance comment.
//!
//! ```sh
//! cargo test -p rl-spv --test mempool_regtest -- --test-threads=1
//! ```

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, RwLock};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rl_p2p::Inv;
use rl_p2p::peer::manager::sixteen_key;
use rl_p2p::peer::transport::{Endpoint, Proxy};
use rl_primitives::address::Address;
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::network::{Chain, Params};
use rl_primitives::tx::RawTx;
use rusqlite::Connection;
use serde_json::json;

use rl_spv::bloom::BloomFilter;
use rl_spv::bloom::policy::{DEFAULT_FP_RATE, MIN_SCAN_FILTER_ELEMENTS, Share};
use rl_spv::live::relay_networks;
use rl_spv::live::verifier::IsdLockVerifier;
use rl_spv::mempool::watch::{MempoolEvent, MempoolWatcher, TxConfirmState};
use rl_spv::params::REGTEST_INSTANTSEND_LLMQ;
use rl_spv::scan::headers::MemoryHeaders;
use rl_spv::scan::tcp::{HeightIndex, TcpScanPeer, fetch_headers};
use rl_spv::scan::{MempoolPeer, PeerError, ScanMessage, ScanPeer};
use rl_spv::sporks::fetch::fetch_sporks;
use rl_spv::store::Store;

/// Spork 2 (`SPORK_INSTANTSEND_ENABLE`) — A3's spork ids, spec 07.
const SPORK_2: i32 = 10001;

// ---------------------------------------------------------------------------
// Regtest environment
// ---------------------------------------------------------------------------

/// Serializes the live tests against any sibling sharing the one regtest
/// env (poison-tolerant, as the other `_live` tests do).
static LIVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_live() -> std::sync::MutexGuard<'static, ()> {
    LIVE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

type Json = serde_json::Value;

/// One JSON-RPC call to a regtest node via `curl` (no HTTP dependency).
fn rpc(port: u16, user: &str, pass: &str, method: &str, params: &[Json]) -> Result<Json, String> {
    let body = json!({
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

/// A node entry from the env json (with its role: `controller` = the
/// faucet/wallet node 0, the rest are smartnodes).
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

fn load_env() -> Result<(Vec<Node>, u64), String> {
    let path = env_json_path();
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("no regtest env ({path:?}): {e} — run `cargo xtask regtest up`"))?;
    let v: Json = serde_json::from_str(&text).map_err(|e| format!("bad env json: {e}"))?;
    let mut nodes = Vec::new();
    for n in v["nodes"].as_array().ok_or("env json: no nodes")? {
        nodes.push(Node {
            idx: n["idx"].as_u64().unwrap_or(0) as usize,
            role: n["role"].as_str().unwrap_or_default().to_string(),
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

/// The env json path: `RAPTOR_LITE_ENV_JSON` or the harness default.
fn env_json_path() -> PathBuf {
    if let Ok(p) = std::env::var("RAPTOR_LITE_ENV_JSON") {
        return Path::new(&p).to_path_buf();
    }
    repo_root()
        .join("tools")
        .join("regtest")
        .join("regtest-env.json")
}

/// xtask regtest verb (runs from this worktree's repo root).
fn xtask_regtest(verb: &str, extra: &[&str]) -> std::process::Output {
    let mut cmd = vec!["run", "--package", "xtask", "--", "regtest", verb];
    cmd.extend_from_slice(extra);
    let out = Command::new("cargo")
        .args(&cmd)
        .current_dir(repo_root())
        .output()
        .unwrap();
    if !out.status.success() {
        eprintln!("xtask {verb}: {}", String::from_utf8_lossy(&out.stderr));
    }
    out
}

/// Bring the env up if needed; leave it up (the gate and later cards
/// reuse it — the sporks/chainlock live tests make the same contract).
fn ensure_env_up() {
    let st = xtask_regtest("status", &[]);
    let st = serde_json::from_slice::<Json>(&st.stdout).unwrap_or(Json::Null);
    if st.get("up").and_then(|x| x.as_bool()) != Some(true) {
        let up = xtask_regtest("up", &[]);
        assert!(
            up.status.success(),
            "regtest up failed: {}",
            String::from_utf8_lossy(&up.stderr)
        );
    }
}

fn unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn fresh_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!("rl-mempool-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// The chain's magic + genesis for regtest (frozen spec 10 values).
const PARAMS: Params = Params::REGTEST;

/// Mock-clock step (s) before each mined block — keeps quorum sessions
/// tracking the tip so InstantSend locks form (the scan_regtest pattern).
const MOCK_STEP_SECS: u64 = 10;
/// Wall-clock wait (s) after each clock bump, for the IS lock to land.
const LOCK_WAIT_SECS: u64 = 2;
/// Bump/mine attempts per block before giving up (mempool must drain).
const CONFIRM_ATTEMPTS: u32 = 8;
/// How long to poll the watcher for the lock / mined state (wall s).
const WATCH_TIMEOUT_SECS: u64 = 90;

/// A fresh watched address on the faucet (node 0 is the only wallet).
fn new_watched_address(faucet: &Node) -> (String, rl_primitives::Hash160) {
    let addr = str_of(&faucet.rpc("getnewaddress", &[]).expect("getnewaddress"));
    let h160 = hash160_of(&addr).expect("faucet address is P2PKH");
    (addr, h160)
}

fn str_of(v: &Json) -> String {
    v.as_str().unwrap_or_default().to_string()
}

fn hash160_of(addr: &str) -> Result<rl_primitives::Hash160, String> {
    match Address::parse(addr, &PARAMS) {
        Ok(Address::P2pkh(h)) => Ok(h),
        other => Err(format!("address {addr} did not parse as P2PKH: {other:?}")),
    }
}

fn height_of(node: &Node) -> Result<u64, String> {
    let info = node.rpc("getblockchaininfo", &[])?;
    info["blocks"]
        .as_u64()
        .ok_or_else(|| "getblockchaininfo: no `blocks` key".to_string())
}

/// Connect `count` scan peers to DISTINCT smartnodes (a filtered peer
/// needs NODE_BLOOM; a non-smartnode's `mempool` reply needs a trickle
/// that frozen mocktime stops — Claude note from A4-4B). A refused
/// handshake falls back to a second connection to an already-accepted
/// smartnode, mirroring scan_regtest's fallback.
fn connect_scan_peers(
    nodes: &[Node],
    store: &MemoryHeaders,
    count: usize,
) -> Result<(Vec<TcpScanPeer>, Vec<Endpoint>), String> {
    let smart: Vec<&Node> = nodes.iter().filter(|n| n.role == "smartnode").collect();
    assert!(!smart.is_empty(), "no smartnode in the env json");
    // P4F-15 (finding 030): one shared index for the round's peers.
    let index = HeightIndex::build(store, 0).expect("height index over the stored headers");
    let mut peers: Vec<TcpScanPeer> = Vec::new();
    let mut eps: Vec<Endpoint> = Vec::new();
    for i in 0..count {
        let pick = i.min(smart.len() - 1); // distinct smartnodes, then reuse the last
        let ep = Endpoint::new("127.0.0.1", smart[pick].p2p_port);
        let peer = TcpScanPeer::connect(PARAMS.magic, ep.clone(), index.clone())
            .map_err(|e| format!("scan peer {i} (node {}) connect: {e}", smart[pick].idx))?;
        peers.push(peer);
        eps.push(ep);
    }
    Ok((peers, eps))
}

/// Build the per-peer mempool-watch filter: one [`Share`] holding the
/// watched hash160 plus deterministic decoys padded to the scan-filter
/// minimum, so the filter keeps the P3-A4-8 full-size shape.
fn watch_share(h160: Hash160) -> Share<usize> {
    let mut decoys: Vec<Hash160> = Vec::new();
    let mut i = 0u8;
    while decoys.len() < MIN_SCAN_FILTER_ELEMENTS as usize {
        // Deterministic decoys: sha256d(h160 ‖ counter) truncated — never
        // equals the real element, unique per counter.
        let mut seed = [0u8; 21];
        seed[..20].copy_from_slice(h160.as_bytes());
        seed[20] = i;
        i += 1;
        let mut b = [0u8; 20];
        let d = Hash256::of(&seed);
        b.copy_from_slice(&d.as_bytes()[..20]);
        let h = Hash160::from_stored(b);
        if h != h160 && !decoys.contains(&h) {
            decoys.push(h);
        }
    }
    Share {
        peer: 0usize,
        hash160s: vec![h160],
        outpoints: Vec::new(),
        decoys,
        pubkeys: Vec::new(),
    }
}

/// Install the watched-hash160 filter on every peer (PLAN §5.9: the
/// watcher runs AFTER `filterload`). Unlike the §5.8 block-scan split —
/// where each real element lands on exactly ONE peer's share — the mempool
/// watcher needs EVERY peer to match the same tx, because cross-peer
/// verification ("a second peer relayed it → Verified") depends on it.
fn install_filter(peers: &mut [TcpScanPeer], h160: Hash160) -> Result<(), String> {
    let filter = watch_share(h160).scan_filter(0, DEFAULT_FP_RATE);
    for (i, p) in peers.iter_mut().enumerate() {
        p.load_filter(&filter)
            .map_err(|e| format!("filterload peer {i}: {e}"))?;
    }
    Ok(())
}

/// Fetch + verify + store every spork message from `ep` (A3's `verify` /
/// `insert`), then report whether spork 2 is active now.
async fn fetch_sporks_active(
    ep: &Endpoint,
    db: &Connection,
    now: i64,
    label: &str,
) -> Result<bool, String> {
    let sporks = fetch_sporks(
        &Params::REGTEST,
        ep,
        Proxy::None,
        Duration::from_secs(10),
        Duration::from_secs(45),
    )
    .await
    .map_err(|e| format!("spork fetch ({label}): {e}"))?;
    assert!(
        !sporks.is_empty(),
        "no spork messages from the regtest node"
    );
    for s in &sporks {
        rl_spv::sporks::verify(s, &Params::REGTEST)
            .map_err(|e| format!("regtest spork {} failed ({label}): {e}", s.spork_id))?;
        rl_spv::sporks::insert(db, s).map_err(|e| format!("spork insert ({label}): {e}"))?;
    }
    rl_spv::sporks::is_active(db, SPORK_2, now).map_err(|e| format!("is_active: {e}"))
}

/// Poll the watcher until `stop` says enough happened or the deadline hits.
/// Returns every event seen (in order). `tick` runs once per poll — (b)
/// uses it to advance the frozen mock clock, which drives the faucet's
/// Poisson trickle relay.
fn step_until(
    watcher: &mut MempoolWatcher<TcpScanPeer>,
    stop: impl Fn(&[MempoolEvent]) -> bool,
    deadline: Duration,
    what: &str,
    mut tick: impl FnMut(),
) -> Vec<MempoolEvent> {
    let mut all = Vec::new();
    let end = Instant::now() + deadline;
    while Instant::now() < end {
        let ev = watcher
            .step()
            .unwrap_or_else(|e| panic!("watcher step ({what}): {e}"));
        all.extend(ev);
        if stop(&all) {
            break;
        }
        tick();
        sleep(Duration::from_millis(200));
    }
    all
}

/// Whether an event list shows the given txid reached `Locked`.
fn saw_lock(events: &[MempoolEvent], txid: &Hash256) -> bool {
    events
        .iter()
        .any(|e| matches!(e, MempoolEvent::Locked { txid: t } if *t == *txid))
}

/// The peer set of the first `Seen` delivery of `txid` (empty if unseen).
fn first_seen_peers(events: &[MempoolEvent], txid: &Hash256) -> Option<Vec<usize>> {
    events
        .iter()
        .find(|e| matches!(&e, MempoolEvent::Seen { tx, .. } if tx.txid() == *txid))
        .and_then(|e| match e {
            MempoolEvent::Seen { peers, .. } => Some(peers.clone()),
            _ => None,
        })
}

/// The largest cumulative peer set over every `Seen` of `txid` (1 =
/// unverified, 2 = a second distinct peer relayed it).
fn max_seen_peers(events: &[MempoolEvent], txid: &Hash256) -> usize {
    events
        .iter()
        .filter_map(|e| match e {
            MempoolEvent::Seen { tx, peers, .. } if tx.txid() == *txid => Some(peers.len()),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

/// The txid from the harness `fund` line (`fund ok txid=<hex> …`).
fn stdout_txid(out: &str) -> String {
    out.lines()
        .find_map(|l| l.strip_prefix("fund ok txid="))
        .expect("fund output has 'fund ok txid='")
        .split_whitespace()
        .next()
        .expect("txid after 'txid='")
        .to_string()
}

/// Advance the mock clock on every node, mine one block on the faucet, and
/// repeat until the mempool drains (the scan_regtest confirmation loop —
/// full mode, where an IS-locked payment confirms without further waits).
fn mine_and_drain(nodes: &[Node], faucet: &Node, mock_t: &mut u64) -> Result<u64, String> {
    let mine_addr = str_of(&faucet.rpc("getnewaddress", &[])?);
    for _ in 0..CONFIRM_ATTEMPTS {
        *mock_t += MOCK_STEP_SECS;
        for n in nodes {
            n.rpc("setmocktime", &[json!(*mock_t)])
                .map_err(|e| format!("setmocktime on node {}: {e}", n.idx))?;
        }
        sleep(Duration::from_secs(LOCK_WAIT_SECS));
        faucet
            .rpc("generatetoaddress", &[json!(1), json!(mine_addr)])
            .map_err(|e| format!("generatetoaddress: {e}"))?;
        let mem = faucet.rpc("getrawmempool", &[])?;
        if mem.as_array().map(Vec::is_empty).unwrap_or(true) {
            return height_of(faucet);
        }
    }
    Err(format!(
        "mempool still non-empty after {CONFIRM_ATTEMPTS} confirm attempts"
    ))
}

/// Mine via the harness (`mine 1`) until the mempool drains — mainnet mode,
/// where InstantSend is off: no lock exists, so nothing gates the block
/// assembler and no mocktime dance is needed (chainlock_live mines 30 this
/// way in the same mode).
fn mine_harness(faucet: &Node) -> Result<u64, String> {
    for _ in 0..CONFIRM_ATTEMPTS {
        let o = xtask_regtest("mine", &["1"]);
        assert!(
            o.status.success(),
            "regtest mine 1 failed: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        sleep(Duration::from_secs(2));
        let mem = faucet.rpc("getrawmempool", &[])?;
        if mem.as_array().map(Vec::is_empty).unwrap_or(true) {
            return height_of(faucet);
        }
    }
    Err("mempool still non-empty after {CONFIRM_ATTEMPTS} harness mine attempts".to_string())
}

/// Restore the default so later cards see a live-chainlock env: `mode full`,
/// jump the mock clock past the 10-minute maturity window, mine one, wait for
/// its ChainLock (the sporks.rs tail pattern — a spork round trip leaves
/// `getbestchainlock` empty until a new block finalises).
///
/// The clock jump is mandatory after a mainnet-mode run: with IS off, every
/// mined tx is unlocked, and TrySignChainTip (quorums_chainlocks.cpp:304-347)
/// refuses to sign a tip while any of the tip's five most recent blocks holds
/// a tx younger than WAIT_FOR_ISLOCK_TIMEOUT (10 * 60 s,
/// quorums_chainlocks.h:67) that is not islocked. Age counts in mocktime, so
/// the frozen clock must be advanced first. `mock_floor` is the caller's last
/// known mocktime; the env json value covers harness-side bumps.
fn restore_full_mode(mock_floor: u64) {
    let (nodes, json_t) = load_env().expect("load env json (restore)");
    let o = xtask_regtest("mode", &["full"]);
    assert!(
        o.status.success(),
        "mode full (restore) failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let target = std::cmp::max(json_t, mock_floor) + 900;
    for n in &nodes {
        n.rpc("setmocktime", &[json!(target)])
            .unwrap_or_else(|e| panic!("setmocktime node {}: {e}", n.idx));
    }
    let o = xtask_regtest("mine", &["1"]);
    assert!(
        o.status.success(),
        "regtest mine 1 failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let st = serde_json::from_slice::<Json>(&xtask_regtest("status", &[]).stdout)
            .unwrap_or(Json::Null);
        if st
            .get("tip_chainlock")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "no chainlock within 60s of mine in full mode (env unhealthy)"
        );
        sleep(Duration::from_secs(3));
    }
}

// ---------------------------------------------------------------------------
// (a) default mode: the lock arrives and verifies — the tx is Instant
// ---------------------------------------------------------------------------

/// A fetch chain: the header index, the (height, header) pairs, the tip.
type HeaderChain = (
    MemoryHeaders,
    Vec<(u64, rl_primitives::block::BlockHeader)>,
    u64,
);

/// Fetch the whole chain over P2P and build both header views: the
/// `MemoryHeaders` index the scan peers need and the `(height, header)`
/// pairs the SML header source reads.
fn headers_to_tip(nodes: &[Node], min_height: u64) -> Result<HeaderChain, String> {
    let n0 = nodes
        .iter()
        .find(|n| n.idx == 0)
        .cloned()
        .ok_or("no node 0")?;
    let ep0 = Endpoint::new("127.0.0.1", n0.p2p_port);
    let headers_vec = fetch_headers(PARAMS.magic, ep0, PARAMS.genesis_hash, Proxy::None)
        .map_err(|e| format!("fetch_headers: {e}"))?;
    eprintln!("fetched {} headers", headers_vec.len());
    if (headers_vec.len() as u64) < min_height + 1 {
        return Err(format!(
            "only {} headers, expected ≥ {} (tip)",
            headers_vec.len(),
            min_height + 1
        ));
    }
    let mut store = MemoryHeaders::new();
    let mut pairs = Vec::with_capacity(headers_vec.len());
    for (i, h) in headers_vec.iter().enumerate() {
        store.push(*h);
        pairs.push((i as u64, *h));
    }
    let tip = (headers_vec.len() - 1) as u64;
    Ok((store, pairs, tip))
}

/// Extend the shared header store with the headers mined past its current
/// tip (up to `until_tip`), fetched from node 0 over P2P. The scan peers
/// hold long-lived shared borrows of the store; a clone is a handle into
/// the same storage (P3-A5-2 made `MemoryHeaders` interior-mutable), so
/// appending through the clone makes the new heights visible to every
/// live peer — resolving the requested height and verifying the
/// merkleblock's PMT against the freshly mined header. Returns the
/// appended `(height, header)` pairs (the verifier's header source needs
/// them too — a post-mine lock verifies against the current tip).
fn extend_headers(
    nodes: &[Node],
    store: &MemoryHeaders,
    until_tip: u64,
) -> Result<Vec<(u64, rl_primitives::block::BlockHeader)>, String> {
    let n0 = nodes
        .iter()
        .find(|n| n.idx == 0)
        .cloned()
        .ok_or("no node 0")?;
    let ep0 = Endpoint::new("127.0.0.1", n0.p2p_port);
    let headers_vec = fetch_headers(PARAMS.magic, ep0, PARAMS.genesis_hash, Proxy::None)
        .map_err(|e| format!("fetch_headers: {e}"))?;
    let have = store.len() as u64; // heights 0..have stored; `have` is the next free
    if ((headers_vec.len() - 1) as u64) < until_tip {
        return Err(format!(
            "node 0 has only {} headers, expected ≥ {until_tip}",
            headers_vec.len()
        ));
    }
    let mut appended = Vec::new();
    let mut handle = store.clone();
    for (i, h) in headers_vec.iter().enumerate() {
        if (i as u64) >= have && (i as u64) <= until_tip {
            handle.push(*h);
            appended.push((i as u64, *h));
        }
    }
    Ok(appended)
}

#[test]
fn mempool_watcher_instant_lock() {
    let _lock = lock_live();
    ensure_env_up();
    let (nodes, mut mock_t) = load_env().expect("load env json");
    let faucet = nodes.iter().find(|n| n.idx == 0).cloned().expect("node 0");
    let smart = nodes
        .iter()
        .find(|n| n.role == "smartnode")
        .cloned()
        .expect("a smartnode");

    // 1. A fresh watched address; headers to the current tip.
    let (addr, h160) = new_watched_address(&faucet);
    let (store, pairs, tip) = headers_to_tip(&nodes, height_of(&faucet).expect("height"))
        .unwrap_or_else(|e| panic!("headers: {e}"));

    // 2. Spork 2 must be ACTIVE (full mode) — the InstantSend gate.
    //    (Plain #[test]: a `#[tokio::test]` runtime would break
    //    TcpScanPeer's own internal block_on.)
    let dir = fresh_dir("sporks-a");
    let data = Store::open_cold(&dir, 0).unwrap_or_else(|e| panic!("cold open: {e}"));
    let ep = Endpoint::new("127.0.0.1", smart.p2p_port);
    let rt = tokio::runtime::Runtime::new().expect("test runtime");
    let spork2 = rt
        .block_on(fetch_sporks_active(
            &ep,
            data.db(),
            unix_secs(),
            "full mode",
        ))
        .unwrap_or_else(|e| panic!("{e}"));
    drop(rt);
    assert!(spork2, "spork 2 must be active in full mode");

    // 3. One smartnode scan peer (trickle!), filter for the watched
    //    hash160, then the watcher.
    let (mut peers, eps) = connect_scan_peers(&nodes, &store, 1).expect("connect");
    install_filter(&mut peers, h160).expect("filterload");
    // Owned height-by-block-hash map (the closure must be 'static).
    let cycle_map: Vec<(Hash256, u64)> = pairs.iter().map(|(h, bh)| (bh.hash(), *h)).collect();
    // The verifier's header source shares storage with the test's handle,
    // so the mined step can extend both views with the new headers.
    let hdr_pairs: Arc<RwLock<Vec<(u64, rl_primitives::block::BlockHeader)>>> =
        Arc::new(RwLock::new(pairs));
    let verifier = IsdLockVerifier::new(
        PARAMS.magic,
        data,
        REGTEST_INSTANTSEND_LLMQ,
        Arc::clone(&hdr_pairs),
        eps,
    )
    .expect("test verifier runtime");
    let mut watcher = MempoolWatcher::new(peers, true);
    watcher.set_tip(tip);
    watcher.with_cycle_lookup(move |hash| {
        cycle_map.iter().find(|(bh, _)| bh == hash).map(|(_, h)| *h)
    });
    // The merkleblock proof (P3-H1): reads the same shared storage as the
    // verifier's header source, so the mined step extends both views with
    // the new header before the peer's merkleblock can be proved.
    {
        let pairs = Arc::clone(&hdr_pairs);
        watcher.with_header_lookup(move |hash| {
            pairs
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .find(|(_, bh)| bh.hash() == *hash)
                .map(|(h, bh)| (*h, bh.merkle_root))
        });
    }
    watcher.with_verifier(Box::new(verifier));
    watcher
        .request_mempool()
        .unwrap_or_else(|e| panic!("request_mempool: {e}"));

    // 4. Drain the baseline (whatever was in the mempool before the
    //    payment — usually nothing), then pay the watched address. The
    //    harness `fund` waits for the IS lock itself, so run it as a child
    //    and poll the watcher while it works.
    let baseline = step_until(
        &mut watcher,
        |_| false,
        Duration::from_secs(3),
        "baseline",
        || {},
    );
    let mut child = Command::new("cargo")
        .args([
            "run",
            "--package",
            "xtask",
            "--",
            "regtest",
            "fund",
            &addr,
            "1.0",
        ])
        .current_dir(repo_root())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn xtask fund");
    let mut events = baseline;
    let start = Instant::now();
    while child.try_wait().expect("try_wait").is_none() {
        assert!(
            Instant::now() - start < Duration::from_secs(WATCH_TIMEOUT_SECS),
            "fund did not finish within {WATCH_TIMEOUT_SECS}s"
        );
        let ev = watcher
            .step()
            .unwrap_or_else(|e| panic!("watcher step (funding): {e}"));
        events.extend(ev);
        sleep(Duration::from_millis(200));
    }
    let status = child.wait().expect("fund wait");
    let mut out = String::new();
    let mut err = String::new();
    {
        use std::io::Read;
        child
            .stdout
            .take()
            .and_then(|mut s| s.read_to_string(&mut out).ok())
            .expect("stdout piped");
        child
            .stderr
            .take()
            .and_then(|mut s| s.read_to_string(&mut err).ok())
            .expect("stderr piped");
    }
    eprintln!("fund: {out}\n{err}");
    assert!(status.success(), "fund failed: {out}{err}");
    let txid_str = stdout_txid(&out);
    let txid = Hash256::from_display_hex(&txid_str)
        .unwrap_or_else(|e| panic!("fund txid {txid_str}: {e}"));
    eprintln!("funded {txid_str} → {addr}");

    // The lock frame may still be in flight when `fund` returns (it stops
    // at the node-side `instantlock` flag): settle until the watcher has
    // processed it for this txid.
    let settle = step_until(
        &mut watcher,
        |all| saw_lock(all, &txid),
        Duration::from_secs(30),
        "lock settle",
        || {},
    );
    events.extend(settle);

    // 5. The tx was seen from exactly the one peer (Unverified), then a
    //    VERIFIED lock arrived: the tx is "Instant".
    let seen_peers = first_seen_peers(&events, &txid)
        .unwrap_or_else(|| panic!("no Seen event for {txid_str} in {events:?}"));
    assert_eq!(seen_peers.len(), 1, "seen from one peer: {seen_peers:?}");
    assert_eq!(
        watcher.state(&txid),
        Some(TxConfirmState::Instant),
        "state after lock (events: {events:?})"
    );
    assert!(watcher.is_instant(&txid), "the tx must be reported Instant");
    assert!(saw_lock(&events, &txid), "no Locked event for {txid_str}");
    // The "Instant" verdict at the moment of the lock (the state goes
    // on to Mined after the block — a terminal state).
    let instant_at_lock = watcher.is_instant(&txid);

    // 6. Mine one block: the merkleblock's PMT marks the tx mined.
    let new_tip = mine_and_drain(&nodes, &faucet, &mut mock_t).expect("mine_and_drain");
    assert_eq!(new_tip, tip + 1, "expected exactly one new block");
    // The peer's shared header view was built pre-mine; extend it (a
    // clone is the same storage) so it resolves the new height, then
    // advance the watcher's tip and the verifier's header source (a lock
    // that (re)arrives after the mine verifies against the current tip).
    let new_pairs = extend_headers(&nodes, &store, new_tip).expect("extend headers");
    watcher
        .extend_heights(&store)
        .unwrap_or_else(|e| panic!("extend heights: {e}"));
    watcher.set_tip(new_tip);
    {
        let mut g = hdr_pairs.write().unwrap_or_else(|e| e.into_inner());
        g.extend(new_pairs);
    }
    watcher
        .request_filtered_blocks(&[new_tip])
        .unwrap_or_else(|e| panic!("request_filtered_blocks: {e}"));
    let mined_events = step_until(
        &mut watcher,
        |all| saw_gone(all, &txid),
        Duration::from_secs(WATCH_TIMEOUT_SECS),
        "waiting for mined",
        || {},
    );
    let events = {
        let mut all = events;
        all.extend(mined_events);
        all
    };
    assert_eq!(
        watcher.state(&txid),
        Some(TxConfirmState::Mined),
        "state after block (events: {events:?})"
    );

    let report = json!({
        "test": "mempool_watcher_instant_lock",
        "mode": "full",
        "spork2_active": spork2,
        "txid": txid_str,
        "watched_address": addr,
        "seen_peers": seen_peers,
        "instant": instant_at_lock,
        "locked_event": saw_lock(&events, &txid),
        "state_after_lock": "Instant",
        "mined": true,
        "tip_before": tip,
        "tip_after": new_tip,
    });
    println!("{report}");
    write_report("instant_lock", &report);
}

/// Whether an event list shows `Gone` for the given txid.
fn saw_gone(events: &[MempoolEvent], txid: &Hash256) -> bool {
    events
        .iter()
        .any(|e| matches!(e, MempoolEvent::Gone { txid: t, .. } if *t == *txid))
}

/// The acceptance JSON for the card comment (one file, latest run wins per
/// test; both runs append their own object).
fn write_report(tag: &str, report: &Json) {
    // The cargo build dir (P6-E0): cargo sets CARGO_TARGET_TMPDIR to
    // <build dir>/tmp at compile time, so its parent is the build dir —
    // a custom CARGO_TARGET_DIR lands there too, not a hand-built target/.
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .parent()
        .map(PathBuf::from)
        .unwrap_or_default();
    let _ = std::fs::create_dir_all(&path);
    let file = path.join("mempool_acceptance.json");
    let existing = std::fs::read_to_string(&file).unwrap_or_default();
    let mut doc: Json = serde_json::from_str(&existing).unwrap_or(json!({}));
    doc[tag] = report.clone();
    let _ = std::fs::write(&file, serde_json::to_string_pretty(&doc).unwrap());
}

// ---------------------------------------------------------------------------
// (b) `regtest mode mainnet`: no lock, nothing waits
// ---------------------------------------------------------------------------

#[test]
fn mempool_watcher_no_lock_mode_mainnet() {
    let _lock = lock_live();
    ensure_env_up();
    let (nodes, _mock_t) = load_env().expect("load env json");
    let faucet = nodes.iter().find(|n| n.idx == 0).cloned().expect("node 0");

    // 1. Switch to mainnet mode: spork 2 becomes INACTIVE (the harness
    //    re-signs it with the off timestamp — strictly newer, so the
    //    re-fetch wins).
    let o = xtask_regtest("mode", &["mainnet"]);
    assert!(
        o.status.success(),
        "mode mainnet failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let dir = fresh_dir("sporks-b");
    let data = Store::open_cold(&dir, 0).unwrap_or_else(|e| panic!("cold open: {e}"));
    let smart0 = nodes
        .iter()
        .find(|n| n.role == "smartnode")
        .cloned()
        .expect("a smartnode");
    let ep = Endpoint::new("127.0.0.1", smart0.p2p_port);
    let rt = tokio::runtime::Runtime::new().expect("test runtime");
    let spork2 = rt
        .block_on(fetch_sporks_active(
            &ep,
            data.db(),
            unix_secs(),
            "mode mainnet",
        ))
        .unwrap_or_else(|e| panic!("{e}"));
    drop(rt);
    assert!(!spork2, "spork 2 must be inactive in mode mainnet");

    // 2. Two peers (two distinct smartnodes): a tx seen from one is
    //    Unverified; the second distinct peer upgrades it to Verified —
    //    WITHOUT any lock.
    let (store, pairs, tip) = headers_to_tip(&nodes, height_of(&faucet).expect("height"))
        .unwrap_or_else(|e| panic!("headers: {e}"));
    let (addr, h160) = new_watched_address(&faucet);
    let (mut peers, _eps) = connect_scan_peers(&nodes, &store, 2).expect("connect 2 peers");
    install_filter(&mut peers, h160).expect("filterload");
    // The merkleblock proof (P3-H1): a header view the mine step extends
    // with the new blocks before their merkleblocks can be proved.
    let hdr_pairs: Arc<RwLock<Vec<(u64, rl_primitives::block::BlockHeader)>>> =
        Arc::new(RwLock::new(pairs));
    let mut watcher = MempoolWatcher::new(peers, false); // InstantSend OFF
    {
        let pairs = Arc::clone(&hdr_pairs);
        watcher.with_header_lookup(move |hash| {
            pairs
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .find(|(_, bh)| bh.hash() == *hash)
                .map(|(h, bh)| (*h, bh.merkle_root))
        });
    }
    watcher.set_tip(tip);
    watcher
        .request_mempool()
        .unwrap_or_else(|e| panic!("request_mempool: {e}"));
    let _baseline = step_until(
        &mut watcher,
        |_| false,
        Duration::from_secs(3),
        "baseline",
        || {},
    );

    // 3. Pay the watched address (direct RPC — the harness `fund` would
    //    spend 60 s waiting for a lock that mainnet mode never forms).
    let txid_str = str_of(
        &faucet
            .rpc("sendtoaddress", &[json!(addr), json!(1.0)])
            .expect("sendtoaddress"),
    );
    let txid =
        Hash256::from_display_hex(&txid_str).unwrap_or_else(|e| panic!("txid {txid_str}: {e}"));
    eprintln!("paid {txid_str} → {addr} (mainnet mode: no lock expected)");

    // 4. Two deliveries, two distinct peers → Verified. No lock is ever
    //    verified (there is none), so nothing may ever wait: the state
    //    change is purely peer-relay driven.
    //
    // The faucet (node 0) is not a smartnode, so ITS outgoing tx invs ride
    // the Poisson trickle (net_processing.cpp SendMessages: fSendTrickle =
    // whitelisted || smartnode-mode || nNextInvSend elapsed), and that
    // trickle is driven by GetTime() — the frozen mock clock. Advance it
    // the same way the harness's own `fund` loop does (rl_env.py cmd_fund:
    // mock_bump 3 s per poll) so the deliveries actually happen.
    let (_nodes_post, mock_t0) = load_env().expect("load env json (post-mode-switch)");
    let mut mock_t = mock_t0;
    let events = step_until(
        &mut watcher,
        |all| max_seen_peers(all, &txid) >= 2,
        Duration::from_secs(WATCH_TIMEOUT_SECS),
        "waiting for 2nd peer",
        || {
            mock_t += 3;
            for n in &nodes {
                let _ = n.rpc("setmocktime", &[json!(mock_t)]);
            }
        },
    );
    let seen_peers = watcher.delivered_by(&txid);
    assert!(
        seen_peers.len() >= 2,
        "tx never delivered twice (events: {events:?})"
    );
    assert_eq!(seen_peers.len(), 2, "seen from two peers: {seen_peers:?}");
    assert_ne!(seen_peers[0], seen_peers[1], "distinct peers");
    assert_eq!(
        watcher.state(&txid),
        Some(TxConfirmState::Verified),
        "two peers must mean Verified, not Instant (events: {events:?})"
    );
    assert!(
        !watcher.is_instant(&txid),
        "nothing may be Instant without a lock"
    );
    assert!(
        !saw_lock(&events, &txid),
        "no lock may be verified in mode mainnet"
    );
    let verified_by_second_peer = true;

    // 5. Mine (harness; mainnet mode has no lock gate) until the mempool
    //    drains; the block's merkleblock marks the tx mined.
    let new_tip = mine_harness(&faucet).expect("mine_harness");
    assert!(new_tip > tip, "expected a new block");
    // The peer's shared header view was built pre-mine; extend it with the
    // new blocks so their merkleblocks can be proved (P3-H1), then
    // advance the peer's height index and the watcher's tip.
    let new_pairs = extend_headers(&nodes, &store, new_tip).expect("extend headers");
    {
        let mut g = hdr_pairs.write().unwrap_or_else(|e| e.into_inner());
        g.extend(new_pairs);
    }
    watcher
        .extend_heights(&store)
        .unwrap_or_else(|e| panic!("extend heights: {e}"));
    watcher.set_tip(new_tip);
    watcher
        .request_filtered_blocks(&(tip + 1..=new_tip).collect::<Vec<_>>())
        .unwrap_or_else(|e| panic!("request_filtered_blocks: {e}"));
    let mined_events = step_until(
        &mut watcher,
        |all| saw_gone(all, &txid),
        Duration::from_secs(WATCH_TIMEOUT_SECS),
        "waiting for mined",
        || {},
    );
    let events = {
        let mut all = events;
        all.extend(mined_events);
        all
    };
    assert_eq!(
        watcher.state(&txid),
        Some(TxConfirmState::Mined),
        "state after block (events: {events:?})"
    );
    assert!(
        !saw_lock(&events, &txid),
        "no lock may be verified in mode mainnet"
    );

    // 6. Restore the default so later cards see a live-chainlock env
    //    (advances mocktime past the 10-min maturity window first).
    restore_full_mode(mock_t);

    let report = json!({
        "test": "mempool_watcher_no_lock_mode_mainnet",
        "mode": "mainnet",
        "spork2_active": spork2,
        "txid": txid_str,
        "watched_address": addr,
        "seen_peers": seen_peers,
        "verified_by_second_peer": verified_by_second_peer,
        "locked_event": false,
        "instant_ever": false,
        "mined": true,
        "tip_before": tip,
        "tip_after": new_tip,
    });
    println!("{report}");
    write_report("no_lock_mode_mainnet", &report);
}

// ---------------------------------------------------------------------------
// F17's rest (P4-A2-4): the second relay must come from a different /16 —
// scripted peers, no regtest env (the gate is pure state-machine logic).
// ---------------------------------------------------------------------------

/// A scripted in-memory [`MempoolPeer`]: enqueued [`ScanMessage`]s come out
/// of `next_message`; every request is accepted (nothing is recorded —
/// the test asserts on states and events only).
struct ScriptedPeer {
    queue: VecDeque<ScanMessage>,
}

impl ScanPeer for ScriptedPeer {
    fn load_filter(&mut self, _filter: &BloomFilter) -> Result<(), PeerError> {
        Ok(())
    }
    fn request_filtered_blocks(&mut self, _heights: &[u64]) -> Result<(), PeerError> {
        Ok(())
    }
    fn request_txs(&mut self, _txids: &[Hash256]) -> Result<(), PeerError> {
        Ok(())
    }
    fn add_elements(&mut self, _items: &[Vec<u8>]) -> Result<(), PeerError> {
        Ok(())
    }
    fn next_message(&mut self) -> Option<ScanMessage> {
        self.queue.pop_front()
    }
}

impl MempoolPeer for ScriptedPeer {
    fn request_mempool(&mut self) -> Result<(), PeerError> {
        Ok(())
    }
    fn request_invs(&mut self, _invs: &[Inv]) -> Result<(), PeerError> {
        Ok(())
    }
}

/// F17's rest (P4-A2-4): once the watcher knows each peer's /16 network
/// (`with_peer_networks`, from the dialed endpoint), a tx is `Verified`
/// by two relays ONLY when the relaying peers sit in different /16s — a
/// same-/16 second delivery leaves it `Unverified`, and a later delivery
/// from a different /16 still upgrades it. Without keys (legacy callers)
/// the pre-F17 two-distinct-peers rule applies unchanged.
#[test]
fn second_relay_requires_a_different_16() {
    let tx = RawTx {
        version: 3,
        tx_type: 0,
        inputs: Vec::new(),
        outputs: Vec::new(),
        nlocktime: 42,
        extra_payload: Vec::new(),
    };
    let txid = tx.txid();

    // The keys are exactly what live mode derives from endpoints: two
    // 10.0.x addresses share one /16, an 11.0.x does not.
    assert_eq!(sixteen_key("10.0.0.1"), sixteen_key("10.0.99.2"));
    assert_ne!(sixteen_key("10.0.0.1"), sixteen_key("11.0.0.1"));

    fn make_peers(n: usize) -> Vec<ScriptedPeer> {
        (0..n)
            .map(|_| ScriptedPeer {
                queue: VecDeque::new(),
            })
            .collect()
    }

    // 1. Same-/16 second delivery: stays Unverified, no upgrade event.
    let mut peers = make_peers(2);
    peers[0].queue.push_back(ScanMessage::Tx(tx.clone()));
    peers[1].queue.push_back(ScanMessage::Tx(tx.clone()));
    let mut w: MempoolWatcher<ScriptedPeer> = MempoolWatcher::new(peers, false);
    w.with_peer_networks(vec![sixteen_key("10.0.0.1"), sixteen_key("10.0.99.2")]);
    let events = w.step().unwrap();
    assert_eq!(
        w.state(&txid),
        Some(TxConfirmState::Unverified),
        "a same-/16 second relay is ONE observer — no upgrade (events: {events:?})"
    );
    assert_eq!(
        w.delivered_by(&txid),
        vec![0, 1],
        "both deliveries credited"
    );
    assert_eq!(
        events.len(),
        1,
        "only the first delivery fires Seen; the same-/16 second is silent (events: {events:?})"
    );

    // 2. A delivery from a different /16 then upgrades it to Verified.
    let mut peers = make_peers(3);
    for p in peers.iter_mut() {
        p.queue.push_back(ScanMessage::Tx(tx.clone()));
    }
    let mut w: MempoolWatcher<ScriptedPeer> = MempoolWatcher::new(peers, false);
    w.with_peer_networks(vec![
        sixteen_key("10.0.0.1"),
        sixteen_key("10.0.99.2"),
        sixteen_key("11.0.0.1"),
    ]);
    let events = w.step().unwrap();
    assert_eq!(
        w.state(&txid),
        Some(TxConfirmState::Verified),
        "the different-/16 third relay upgrades (events: {events:?})"
    );
    assert_eq!(w.delivered_by(&txid), vec![0, 1, 2]);
    let seens: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            MempoolEvent::Seen { peers, .. } => Some(peers.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        seens,
        vec![vec![0], vec![0, 1, 2]],
        "first delivery Seen alone; the upgrade Seen carries the full set"
    );

    // 3. Legacy callers (no keys): the pre-F17 rule — any two distinct
    //    peers verify.
    let mut peers = make_peers(2);
    peers[0].queue.push_back(ScanMessage::Tx(tx.clone()));
    peers[1].queue.push_back(ScanMessage::Tx(tx.clone()));
    let mut w: MempoolWatcher<ScriptedPeer> = MempoolWatcher::new(peers, false);
    let events = w.step().unwrap();
    assert_eq!(
        w.state(&txid),
        Some(TxConfirmState::Verified),
        "without keys the legacy two-peer rule applies (events: {events:?})"
    );
    assert!(
        !w.is_instant(&txid),
        "two relays are Verified, never Instant"
    );
}

/// P4-A2-F3: the live mempool's /16 second-relay gate is OFF on regtest —
/// a local harness is ONE /16 (every peer is `127.0.0.1`), so under the
/// gate no relay could ever leave a tx `Unverified`. The chain params
/// decide, never the addresses: with regtest params the two loopback
/// relays run the legacy two-distinct-peers rule and lift the tx to
/// `Verified` (the CLI's "pending" — e2e scenario 2 "seen but not mined
/// ⇒ pending"); with mainnet params the same two loopback relays are one
/// observer and leave it `Unverified`.
#[test]
fn regtest_runs_the_legacy_relay_rule() {
    let tx = RawTx {
        version: 3,
        tx_type: 0,
        inputs: Vec::new(),
        outputs: Vec::new(),
        nlocktime: 42,
        extra_payload: Vec::new(),
    };
    let txid = tx.txid();

    // The two harness peers: both 127.0.0.1, exactly like the live env.
    let eps = vec![
        Endpoint::new("127.0.0.1", 18444),
        Endpoint::new("127.0.0.1", 18445),
    ];
    assert_eq!(
        sixteen_key(&eps[0].host),
        sixteen_key(&eps[1].host),
        "the local harness is one /16"
    );

    // Mainnet params: the gate installs the keys — two loopback relays
    // are one observer, the tx stays Unverified.
    let keys = relay_networks(Chain::Mainnet, &eps).expect("mainnet keeps the /16 gate");
    assert_eq!(keys, vec![sixteen_key("127.0.0.1"); 2]);
    let mut peers: Vec<ScriptedPeer> = (0..2)
        .map(|_| ScriptedPeer {
            queue: VecDeque::new(),
        })
        .collect();
    for p in &mut peers {
        p.queue.push_back(ScanMessage::Tx(tx.clone()));
    }
    let mut w: MempoolWatcher<ScriptedPeer> = MempoolWatcher::new(peers, false);
    w.with_peer_networks(keys);
    let events = w.step().unwrap();
    assert_eq!(
        w.state(&txid),
        Some(TxConfirmState::Unverified),
        "mainnet params under the gate: two same-/16 loopback relays are one observer (events: {events:?})"
    );

    // Regtest params: the gate is off — the SAME two loopback relays lift
    // the tx to Verified (the CLI's "pending").
    assert_eq!(
        relay_networks(Chain::Regtest, &eps),
        None,
        "regtest runs the legacy two-peer rule"
    );
    let mut peers: Vec<ScriptedPeer> = (0..2)
        .map(|_| ScriptedPeer {
            queue: VecDeque::new(),
        })
        .collect();
    for p in &mut peers {
        p.queue.push_back(ScanMessage::Tx(tx.clone()));
    }
    let mut w: MempoolWatcher<ScriptedPeer> = MempoolWatcher::new(peers, false);
    let events = w.step().unwrap();
    assert_eq!(
        w.state(&txid),
        Some(TxConfirmState::Verified),
        "regtest params: two loopback relays ⇒ Verified / \"pending\" (events: {events:?})"
    );
    assert!(
        !w.is_instant(&txid),
        "two relays are Verified, never Instant"
    );
}
