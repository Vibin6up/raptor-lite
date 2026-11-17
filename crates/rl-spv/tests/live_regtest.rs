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
//! `live_mempool_full_mode` and `live_mempool_mode_mainnet` (P3-B4-8,
//! PLAN §5.2 step 8, §5.9) then run the one-shot `mempool` phase from a
//! FRESH [`LiveNet`] in each harness mode: fund first (the full-mode
//! `fund` returns once the IS lock has formed), then call `mempool` —
//! Core's `mempool` reply announces each listed tx's isdlock too
//! (net_processing.cpp:4572-4577), so the one-shot sync still yields
//! `Locked` even though the lock formed before the filters were up.
//! Full mode asserts `Seen` from at least 1 peer plus `Locked`: the
//! verified lock ends the tx's Unverified state before the second peer's
//! tx data is processed, so no second `Seen` event is emitted (PLAN
//! §5.9). Mode mainnet: the same order gives `Seen` from two peers, no
//! `Locked`, within the 20 s cap. Only
//! smartnode endpoints are used: a non-smartnode's `mempool` reply
//! needs a trickle that the frozen mock clock stops
//! (net_processing.cpp:4557), so a controller endpoint would sit silent
//! and `Seen` would count one peer.
//!
//! The tests print an `E2E-SKIP:` marker and pass unless a live regtest environment
//! is present — bring it up first: `cargo xtask regtest up`.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use rl_p2p::cmd::names;
use rl_p2p::discovery::{Inv, InvList, InvType};
use rl_p2p::framing::Frame;
use rl_p2p::peer::handshake::{Handshake, HandshakeConfig};
use rl_p2p::peer::transport::Transport;
use rl_primitives::address::Address as PrimAddress;
use rl_primitives::block::{BlockHash, BlockHeader};
use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::network::{Chain, Params as PrimParams};
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_spv::bloom::policy::WatchSet;
use rl_spv::live::LiveNet;
use rl_spv::mempool::watch::MempoolEvent;
use rl_spv::peers::{AddressStore, Endpoint, PeerRecord, SqliteAddressStore};
use rl_spv::scan::scanner::ScanEvent;
use rl_spv::store::Store;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use tokio::net::{TcpListener, TcpStream};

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

/// The nodes plus the harness mock clock (the env json's `mocktime`,
/// bumped by harness verbs — the bump loops start from it).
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

fn skip_if_no_env() -> Option<(Vec<Node>, u64)> {
    let (nodes, mock_time) = match load_env() {
        Ok(n) => n,
        Err(e) => {
            eprintln!("E2E-SKIP: live_regtest: {e}");
            return None;
        }
    };
    // The env file existing does not mean the cluster is up: a dead node
    // would fail the whole suite, so probe node 0 and skip when it is down.
    if let Err(e) = height_of(&nodes[0]) {
        eprintln!("E2E-SKIP: live_regtest: node 0 not reachable: {e}");
        return None;
    }
    Some((nodes, mock_time))
}

fn height_of(node: &Node) -> Result<u64, String> {
    let info = node.rpc("getblockchaininfo", &[])?;
    info["blocks"]
        .as_u64()
        .ok_or_else(|| "getblockchaininfo: no `blocks` key".to_string())
}

/// Poll until every env node reports `tip` as its chain tip (P4-A2-F1):
/// all nodes share the 127.0.0.1 /16, so the §5.3 cap (2 per /16) lets a
/// sync pick any 2 of the 5 — a node still propagating a freshly mined
/// block flapped the reorg test's second sync. Bounded at 30 s; on
/// timeout fails with each node's height.
fn settle_tip(nodes: &[Node], tip: u64) {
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
            return;
        }
        assert!(
            Instant::now() < deadline,
            "env did not settle at tip {tip} within 30s (heights: {heights:?})"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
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
// Live-harness helpers (P3-B4-8: the mode-switching mempool tests)
// ---------------------------------------------------------------------------

/// Serializes this binary's live tests against each other: the mempool
/// tests flip the shared harness's `regtest mode` globally, so a sibling
/// running in parallel would lose its spork state (the gate runs the
/// binary with `--test-threads=1`; this covers manual parallel runs).
static LIVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_live() -> std::sync::MutexGuard<'static, ()> {
    LIVE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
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
/// reuse it — the mempool/chainlock live tests make the same contract).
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

/// Restore the default so later cards see a live-chainlock env: `mode
/// full`, jump the mock clock past the 10-minute maturity window, mine
/// one, wait for its ChainLock (the mempool_regtest/chainlock_live tail
/// pattern — with IS off, TrySignChainTip refuses to sign a tip whose
/// five newest blocks hold an un-locked tx younger than 10 min, quorum
/// time). `mock_floor` is the caller's last known mocktime.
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
        std::thread::sleep(Duration::from_secs(3));
    }
}

/// Restores the harness to full mode on every exit from a mode-switching
/// test (P4-A2-F1): a panic mid-test must not leave the shared env in
/// mainnet mode — the next binary's `mempool_watcher_instant_lock` needs
/// a live-chainlock full-mode env. On normal completion the restore runs
/// directly (a failure there still fails the test); while unwinding it is
/// best-effort.
struct RestoreFullMode(u64);

impl Drop for RestoreFullMode {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                restore_full_mode(self.0);
            }))
            .is_ok();
            eprintln!(
                "reorg test panicked; restore_full_mode {} (env left as found)",
                if ok { "ok" } else { "FAILED" }
            );
        } else {
            restore_full_mode(self.0);
        }
    }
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

/// Whether an event list shows `Locked` for the given txid.
fn saw_lock(events: &[MempoolEvent], txid: &Hash256) -> bool {
    events
        .iter()
        .any(|e| matches!(e, MempoolEvent::Locked { txid: t } if *t == *txid))
}

/// The largest cumulative peer set over every `Seen` of `txid` (1 =
/// unverified, 2 = a second distinct peer relayed it — PLAN §5.9).
fn max_seen_peers(events: &[MempoolEvent], txid: &Hash256) -> usize {
    events
        .iter()
        .filter_map(|e| match e {
            MempoolEvent::Seen { tx, peers } if tx.txid() == *txid => Some(peers.len()),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

/// Poll until EVERY smartnode's mempool holds `txid`, bumping the mock
/// clock +3 s per round (the harness `fund` pace) so the faucet's
/// outgoing inv flushes. Under the frozen clock the faucet (node 0) is
/// not a smartnode, so its relays sit in the Poisson trickle until the
/// clock moves (net_processing.cpp:4523) — `fund` itself only waits for
/// the IS lock, i.e. until the QUORUM MEMBERS received the tx; the other
/// smartnodes may still be missing it. A one-shot `mempool` whose two
/// filter peers don't both hold the tx would report one relay, not two.
/// `mock_t` must start at the env's current mocktime (reload it after
/// the last clock-moving verb).
fn wait_tx_on_smartnodes(nodes: &[Node], txid: &str, mut mock_t: u64, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        let mut missing = Vec::new();
        for n in nodes.iter().filter(|n| n.role == "smartnode") {
            let has = n
                .rpc("getrawmempool", &[])
                .ok()
                .and_then(|m| m.as_array().cloned())
                .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(txid)));
            if !has {
                missing.push(n.idx);
            }
        }
        if missing.is_empty() {
            persist_mocktime(mock_t);
            return true;
        }
        if Instant::now() > deadline {
            eprintln!("wait_tx_on_smartnodes: {txid} still missing on {missing:?}");
            persist_mocktime(mock_t);
            return false;
        }
        mock_t += 3;
        for n in nodes {
            if let Err(e) = n.rpc("setmocktime", &[json!(mock_t)]) {
                eprintln!("wait_tx_on_smartnodes: setmocktime node {}: {e}", n.idx);
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Persist the mock clock to the env json (the harness `mock_bump` does
/// the same): a stale `mocktime` would make a later harness verb jump
/// the clock BACKWARD against the nodes' actual clocks, stranding
/// relays.
fn persist_mocktime(mock_t: u64) {
    let path = env_json_path();
    match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<Json>(&text) {
            Ok(mut v) => {
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("mocktime".into(), Json::from(mock_t));
                    match serde_json::to_string_pretty(&v) {
                        Ok(text) => {
                            if let Err(e) = std::fs::write(&path, text) {
                                eprintln!("persist_mocktime: write {path:?}: {e}");
                            }
                        }
                        Err(e) => eprintln!("persist_mocktime: serialize: {e}"),
                    }
                }
            }
            Err(e) => eprintln!("persist_mocktime: bad env json: {e}"),
        },
        Err(e) => eprintln!("persist_mocktime: read {path:?}: {e}"),
    }
}

/// A fresh watched address on the faucet (node 0 is the only wallet),
/// parsed to its hash160 (regtest faucet addresses are P2PKH).
fn new_watched_address(faucet: &Node) -> (String, rl_primitives::hash::Hash160) {
    let addr = str_of(&faucet.rpc("getnewaddress", &[]).expect("getnewaddress"));
    let hash = match PrimAddress::parse(&addr, &PrimParams::REGTEST) {
        Ok(PrimAddress::P2pkh(h)) => h,
        other => panic!("faucet address {addr} did not parse as P2PKH: {other:?}"),
    };
    (addr, hash)
}

// ---------------------------------------------------------------------------
// Scripted P2P peer (the `sml_sync` pattern) — P4F-10
// ---------------------------------------------------------------------------

/// A scripted regtest P2P peer: accepts any number of connections on a
/// fresh localhost port, completes the handshake announcing
/// `starting_height`, then answers every `getheaders` with an EMPTY
/// `headers` frame — nothing beyond the announced height (the Fable F015
/// lie: an unauthenticated, inflated `starting_height`). `delay` is how
/// long the peer stays silent on each new connection before it speaks
/// (F019: the deadline test makes the handshake outlast the pass
/// deadline). Runs on its own thread + runtime so it is independent of
/// `LiveNet`'s runtime; the thread is detached and lives until the test
/// process ends.
struct ScriptedPeer {
    addr: (String, u16),
    /// The height announced on each NEW handshake (P6-A2b: the
    /// detection test flips it while the wallet sits idle).
    height: Arc<AtomicU32>,
    handshakes: Arc<AtomicUsize>,
    rounds: Arc<AtomicUsize>,
    /// GETSPORKS frames received (P6-A2s: the overlap test's count).
    getsporks: Arc<AtomicUsize>,
    /// MEMPOOL frames received (P6-A2s: the clsig fetch's count).
    mempool: Arc<AtomicUsize>,
}

impl ScriptedPeer {
    fn on(host: &str, starting_height: u32, delay: Duration) -> Self {
        Self::on_height(host, Arc::new(AtomicU32::new(starting_height)), delay)
    }

    /// As [`Self::on`] but with a DYNAMIC announced height: the peer
    /// loads it on every handshake, so a test can flip one peer's tip
    /// mid-run (P6-A2b detection — a new tip announced while the wallet
    /// is idle must still be caught by the rotating probe).
    fn on_height(host: &str, height: Arc<AtomicU32>, delay: Duration) -> Self {
        Self::spawn_on(host, height, delay, None)
    }

    /// P6-A2s: as [`Self::on`], but every header/data/spork/mempool
    /// request is RELAYED to a real harness node (fresh dial + handshake
    /// per connection, bidirectional pump) — the wallet syncs valid
    /// blocks through the scripted peer while the test still counts the
    /// spork and mempool frames the wallet itself sent.
    fn on_relay(host: &str, starting_height: u32, relay_to: (String, u16)) -> Self {
        Self::spawn_on(
            host,
            Arc::new(AtomicU32::new(starting_height)),
            Duration::ZERO,
            Some(relay_to),
        )
    }

    fn spawn_on(
        host: &str,
        height: Arc<AtomicU32>,
        delay: Duration,
        relay_to: Option<(String, u16)>,
    ) -> Self {
        let handshakes = Arc::new(AtomicUsize::new(0));
        let rounds = Arc::new(AtomicUsize::new(0));
        let getsporks = Arc::new(AtomicUsize::new(0));
        let mempool = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&handshakes);
        let round_count = Arc::clone(&rounds);
        let spork_count = Arc::clone(&getsporks);
        let mempool_count = Arc::clone(&mempool);
        let (tx, rx) = std::sync::mpsc::channel::<std::net::SocketAddr>();
        let host = host.to_string();
        let height_self = Arc::clone(&height);
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("peer runtime builds");
            rt.block_on(async move {
                let listener = TcpListener::bind((host, 0)).await.expect("bind loopback:0");
                let addr = listener.local_addr().expect("local addr");
                tx.send(addr).expect("addr channel open");
                loop {
                    let (stream, _) = listener.accept().await.expect("accept");
                    // P6-A2s: one task per connection — the relay serves
                    // them concurrently, like a real node: the prefetch
                    // fetches run alongside the gate's own base/segment
                    // fetches, and a sequential pump would strand their
                    // dials in the backlog past the 5 s batch timeout.
                    tokio::spawn(handle_peer_connection(
                        stream,
                        Arc::clone(&height),
                        delay,
                        relay_to.clone(),
                        Arc::clone(&count),
                        Arc::clone(&round_count),
                        Arc::clone(&spork_count),
                        Arc::clone(&mempool_count),
                    ));
                }
            });
        });
        let addr = rx.recv().expect("peer bound");
        Self {
            addr: (addr.ip().to_string(), addr.port()),
            height: height_self,
            handshakes,
            rounds,
            getsporks,
            mempool,
        }
    }

    /// Completed handshakes so far — the F019 count (one per pass).
    /// Bind on `127.0.0.1` (the harness /16).
    fn new(starting_height: u32, delay: Duration) -> Self {
        Self::on("127.0.0.1", starting_height, delay)
    }

    /// Completed handshakes so far — the F019 count (one per pass).
    fn handshake_count(&self) -> usize {
        self.handshakes.load(Ordering::SeqCst)
    }

    /// Probe/pass-round connections only (P4F-13): completed handshakes
    /// minus the base-header fetcher's own dials (classified by their
    /// first substantive frame, `getdata`). A quiet round costs exactly
    /// one of these per peer (the probe); a non-quiet round's pass
    /// adds none when it reuses the probe's handshakes.
    fn round_handshake_count(&self) -> usize {
        self.rounds.load(Ordering::SeqCst)
    }

    /// GETSPORKS frames the wallet sent (P6-A2s).
    fn getsporks_count(&self) -> usize {
        self.getsporks.load(Ordering::SeqCst)
    }

    /// MEMPOOL frames the wallet sent (P6-A2s).
    fn mempool_count(&self) -> usize {
        self.mempool.load(Ordering::SeqCst)
    }
}

/// One accepted connection of the scripted peer (P6-A2s): the handshake,
/// then frame service until the client closes. Each connection runs as
/// its own task on the peer's single-threaded runtime so concurrent
/// connections interleave at their I/O points — the shape of a real node,
/// which the overlap test needs: the prefetch fetches run alongside the
/// gate's own base/segment fetches, and a sequential pump would strand
/// their dials in the backlog past the 5 s batch timeout.
#[allow(clippy::too_many_arguments)] // per-connection state is passed whole
async fn handle_peer_connection(
    stream: TcpStream,
    height: Arc<AtomicU32>,
    delay: Duration,
    relay_to: Option<(String, u16)>,
    count: Arc<AtomicUsize>,
    round_count: Arc<AtomicUsize>,
    spork_count: Arc<AtomicUsize>,
    mempool_count: Arc<AtomicUsize>,
) {
    let cfg = HandshakeConfig {
        magic: PrimParams::REGTEST.magic,
        // P6-A2b: read per connection — the test flips
        // the height while the wallet is idle.
        starting_height: height.load(Ordering::SeqCst) as i32,
        // P6-A2s: the relay peer stands in for a real
        // node, which advertises NODE_BLOOM (Core
        // protocol.h:298, `(1 << 2)`) — the clsig
        // fetch's mempool step skips peers without it.
        // The plain scripted peer keeps the spec-10
        // wallet services (0).
        services: if relay_to.is_some() { 0x0004 } else { 0 },
        ..HandshakeConfig::new(PrimParams::REGTEST.magic)
    };
    let mut hs = Handshake::new(Transport::Direct(stream), cfg);
    if delay > Duration::ZERO {
        tokio::time::sleep(delay).await;
    }
    match hs.start(Duration::from_secs(10)).await {
        Ok(_info) => {
            let mut t = hs.into_inner();
            count.fetch_add(1, Ordering::SeqCst);
            round_count.fetch_add(1, Ordering::SeqCst);
            // A completed handshake counts as a probe/pass
            // round connection until its first SUBSTANTIVE
            // frame says otherwise: the base-header fetcher
            // dials fresh and leads with `getdata` (P4F-13) —
            // subtract it then. A late `verack` (fire-and-
            // forget) never classifies.
            let mut first_substantive = true;
            let mut relay: Option<Transport> = None;
            loop {
                // Relay active: pump both directions until
                // either side closes, then done with this
                // connection.
                if let Some(mut r) = relay.take() {
                    pump_both(&mut t, &mut r).await;
                    break;
                }
                let raw = match t.read_frame().await {
                    Ok(r) => r,
                    Err(_) => break, // client closed
                };
                let f = match Frame::decode(&raw) {
                    Ok(f) => f,
                    Err(_) => continue,
                };
                let mut forwarded = false;
                match f.command.as_str() {
                    // The F015 lie (no relay): nothing above
                    // the announced height — an empty
                    // `headers`. With a relay: forward the
                    // real node's headers.
                    names::GETHEADERS => {
                        if relay_to.is_some()
                            && forward_to_relay(&f, &mut relay, relay_to.as_ref().unwrap()).await
                        {
                            forwarded = true;
                        } else {
                            let frame = Frame::new(
                                PrimParams::REGTEST.magic,
                                rl_p2p::cmd::Command::new(names::HEADERS).unwrap(),
                                Vec::new(),
                            )
                            .unwrap();
                            if t.write_frame(&frame).await.is_err() {
                                break;
                            }
                        }
                    }
                    // P6-A2s: count the wallet's own
                    // `getsporks`. With a relay the real
                    // node answers (the wallet's fresh
                    // spork set); without one, serve one
                    // decodable (unsigned) message so the
                    // burst settles — verification of it
                    // fails, which is exactly the fresh
                    // fetch's failure handling.
                    names::GETSPORKS => {
                        spork_count.fetch_add(1, Ordering::SeqCst);
                        if relay_to.is_some()
                            && forward_to_relay(&f, &mut relay, relay_to.as_ref().unwrap()).await
                        {
                            forwarded = true;
                        } else {
                            let frame = Frame::new(
                                PrimParams::REGTEST.magic,
                                rl_p2p::cmd::Command::new(names::SPORK).unwrap(),
                                dummy_spork_payload(),
                            )
                            .unwrap();
                            if t.write_frame(&frame).await.is_err() {
                                break;
                            }
                        }
                    }
                    // P6-A2s: count the clsig fetch's
                    // `mempool`. With a relay the real
                    // node's mempool (its clsig invs in the
                    // harness default) answers; without
                    // one, an empty inv — no clsig exists.
                    names::MEMPOOL => {
                        mempool_count.fetch_add(1, Ordering::SeqCst);
                        let fwd = relay_to.is_some()
                            && forward_to_relay(&f, &mut relay, relay_to.as_ref().unwrap()).await;
                        if fwd {
                            forwarded = true;
                        } else {
                            let frame = Frame::new(
                                PrimParams::REGTEST.magic,
                                rl_p2p::cmd::Command::new(names::INV).unwrap(),
                                vec![0u8],
                            )
                            .unwrap();
                            if t.write_frame(&frame).await.is_err() {
                                break;
                            }
                        }
                    }
                    // P6-A2s: the chainlock guard's SML history
                    // fetch. With a relay the real node answers
                    // each diff; without one there is no SML
                    // history at all (the fetch times out and
                    // the guard's failure handling is unchanged).
                    names::GETMNLISTD => {
                        if relay_to.is_some()
                            && forward_to_relay(&f, &mut relay, relay_to.as_ref().unwrap()).await
                        {
                            forwarded = true;
                        }
                    }
                    // With a relay, block data flows through
                    // it too (the driver's segment fetches).
                    names::GETDATA => {
                        if first_substantive {
                            round_count.fetch_sub(1, Ordering::SeqCst);
                        }
                        if relay_to.is_some()
                            && forward_to_relay(&f, &mut relay, relay_to.as_ref().unwrap()).await
                        {
                            forwarded = true;
                        }
                    }
                    names::GETBLOCKS => {
                        if relay_to.is_some()
                            && forward_to_relay(&f, &mut relay, relay_to.as_ref().unwrap()).await
                        {
                            forwarded = true;
                        }
                    }
                    // The handshake's verack is fire-and-forget
                    // on both sides — drain it.
                    names::VERACK => {}
                    other => eprintln!("scripted peer: unexpected {other}"),
                }
                if matches!(f.command.as_str(), names::GETHEADERS | names::GETDATA) {
                    first_substantive = false;
                }
                if let Some(mut r) = relay.take().filter(|_| forwarded) {
                    pump_both(&mut t, &mut r).await;
                    break;
                }
            }
        }
        Err(e) => eprintln!("scripted peer: handshake failed: {e}"),
    }
}

/// Forward one frame to the relay, opening it lazily (dial + handshake
/// the real node). A failed open falls back to the caller's local
/// scripted answers (`false`).
async fn forward_to_relay(f: &Frame, relay: &mut Option<Transport>, to: &(String, u16)) -> bool {
    if relay.is_none() {
        match open_relay(to).await {
            Some(r) => *relay = Some(r),
            None => return false,
        }
    }
    match relay.as_mut() {
        Some(r) => r.write_frame(f).await.is_ok(),
        None => false,
    }
}

/// One decodable spork message with an invalid signature (P6-A2s): the
/// scripted peer's `getsporks` answer when there is no relay behind it —
/// `fetch_sporks` accepts the burst (the burst settles), and the
/// wallet's per-message verification rejects it (the fresh fetch's
/// failure handling, unchanged).
fn dummy_spork_payload() -> Vec<u8> {
    use rl_p2p::spork::Spork;
    use rl_primitives::encoding::Encodable;
    let s = Spork {
        spork_id: 10001,
        value: 0,
        time_signed: 0,
        signature: vec![0u8; 96],
    };
    let mut enc = Encoder::new();
    s.encode(&mut enc).expect("spork encodes");
    enc.finish()
}

/// Open the relay: dial the real node and complete its handshake.
async fn open_relay(to: &(String, u16)) -> Option<Transport> {
    let stream = tokio::time::timeout(Duration::from_secs(5), tokio::net::TcpStream::connect(to))
        .await
        .ok()?
        .ok()?;
    // The relay stands in for the wallet on this side too: Core's
    // mempool handler (net_processing.cpp:3661) disconnects a peer
    // requesting `mempool` without NODE_BLOOM, so the clsig fetch would
    // never see the inv.
    let cfg = HandshakeConfig {
        services: 0x0004, // NODE_BLOOM (Core protocol.h:298)
        ..HandshakeConfig::new(PrimParams::REGTEST.magic)
    };
    let mut hs = Handshake::new(Transport::Direct(stream), cfg);
    let _info = hs.start(Duration::from_secs(10)).await.ok()?;
    Some(hs.into_inner())
}

/// Pump frames both ways between two transports until either closes.
/// The relay peer's traffic engine (P6-A2s): everything the wallet
/// writes goes to the real node, everything the node sends comes back.
async fn pump_both(a: &mut Transport, b: &mut Transport) {
    loop {
        tokio::select! {
            res = a.read_frame() => {
                let raw = match res { Ok(raw) => raw, Err(_) => break };
                let f = match Frame::decode(&raw) { Ok(f) => f, Err(_) => break };
                if b.write_frame(&f).await.is_err() { break }
            }
            res = b.read_frame() => {
                let raw = match res { Ok(raw) => raw, Err(_) => break };
                let f = match Frame::decode(&raw) { Ok(f) => f, Err(_) => break };
                if a.write_frame(&f).await.is_err() { break }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The tests
// ---------------------------------------------------------------------------

#[test]
fn live_phases_regtest() {
    let _lock = lock_live();
    let Some((nodes, _mock_time)) = skip_if_no_env() else {
        return;
    };
    let dir = fresh_dir();
    let endpoints: Vec<(String, u16)> = nodes
        .iter()
        .map(|n| ("127.0.0.1".to_string(), n.p2p_port))
        .collect();

    let net = LiveNet::new(Chain::Regtest, &dir, endpoints, None)
        .unwrap_or_else(|e| panic!("LiveNet::new: {e}"));

    // ---- 1. headers reach the node's tip --------------------------------
    let node_tip = height_of(&nodes[0]).unwrap_or_else(|e| panic!("oracle getblockcount: {e}"));
    // Settle before reading the tip (P4-A2-F2): a sibling that mined via
    // raw `generatetoaddress` (this test itself, the reorg test,
    // scan_regtest) can leave node 0 ahead of the others, and the /16 cap
    // lets the first sync pick a stale peer — `tip1 == node_tip` would flake.
    settle_tip(&nodes, node_tip);
    let tip1 = net.headers().unwrap_or_else(|e| panic!("headers: {e}"));
    assert_eq!(
        tip1.height, node_tip,
        "headers must reach the node's tip (node {node_tip}, synced {})",
        tip1.height
    );
    // The committed prefix is sync-gated through the tip. The background
    // audit catches up without a restart (P4-G-F2): the drain no longer
    // waits, so the mark may lag the tip when the first pass returns — a
    // steady round (`headers()` on the same net) collects what settled and
    // advances the persisted mark.
    let mut audited = tip1.pow_verified_through;
    for _ in 0..20 {
        if audited >= tip1.height {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
        let r = net
            .headers()
            .unwrap_or_else(|e| panic!("headers (audit poll): {e}"));
        audited = r.pow_verified_through;
    }
    assert_eq!(
        audited, tip1.height,
        "the audit mark reaches the tip without a restart (tip {}, audited {audited})",
        tip1.height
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

    // P4-A2-F2 (R1F's fix): the confirm loop mines via raw `generatetoaddress`
    // and can mine MORE THAN ONE block (it retries until the mempool drains),
    // so settle every env node to node 0's post-confirm height — never
    // `start + 1`. Without it the /16 cap (2 of 5 peers) lets the re-sync
    // pick a node still propagating the mined block and `tip2.height > start`
    // flakes on a stale tip.
    let post_tip = height_of(&nodes[0]).unwrap_or_else(|e| panic!("oracle getblockcount: {e}"));
    settle_tip(&nodes, post_tip);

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

// ---------------------------------------------------------------------------
// (P3-B4-8) one-shot `mempool`, full mode: Seen from ≥1 peer + Locked
// ---------------------------------------------------------------------------

/// Reorg across a process restart (P3-B4-10, PLAN §5.10): sync to the
/// tip in full mode, then — in mainnet mode (spork 19 off, so
/// EnforceBestChainLock cannot reset an invalidated block's failure
/// flags) — confirm a fresh payment in a new block. Invalidating that
/// block on the WHOLE mesh drops the nodes' tip one block. A *new*
/// process (empty `TipState`, same chain dir) cannot infer the fork from
/// its own state — the pre-sync `getheaders` probe must: an empty reply
/// from a peer whose tip is below the stored tip puts the fork at that
/// height. ≥2 unanimous votes follow the fork: the store is truncated
/// and `forked_at` is set. Reconsider reconnects the block; a third
/// process syncs the old tip back as an extension (`forked_at` None).
#[test]
fn live_reorg_across_restart() {
    let _lock = lock_live();
    let Some((nodes, mock_time)) = skip_if_no_env() else {
        return;
    };
    // P4-A2-F1: restore full mode even if this test panics, so one red
    // can't fail `mempool_watcher_instant_lock` in the next binary.
    let _restore = RestoreFullMode(mock_time);
    let dir = fresh_dir();
    let endpoints: Vec<(String, u16)> = nodes
        .iter()
        .map(|n| ("127.0.0.1".to_string(), n.p2p_port))
        .collect();
    let wallet = nodes
        .iter()
        .find(|n| n.idx == 0)
        .cloned()
        .unwrap_or_else(|| panic!("no wallet node (0) in env"));

    // ---- 1. sync to the harness tip (full mode) -------------------------
    let net = LiveNet::new(Chain::Regtest, &dir, endpoints.clone(), None)
        .unwrap_or_else(|e| panic!("LiveNet::new: {e}"));
    let tip1 = net.headers().unwrap_or_else(|e| panic!("headers: {e}"));
    assert!(tip1.forked_at.is_none(), "a first sync has no fork");

    // ---- 2. a fresh payment in mainnet mode, mined in one block --------
    let o = xtask_regtest("mode", &["mainnet"]);
    assert!(
        o.status.success(),
        "mode mainnet failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let (addr, _h160) = new_watched_address(&wallet);
    let paid_txid = Txid::from_display_hex(&str_of(
        &wallet
            .rpc("sendtoaddress", &[json!(&addr), json!("0.5")])
            .unwrap_or_else(|e| panic!("sendtoaddress: {e}")),
    ))
    .unwrap_or_else(|e| panic!("txid hex: {e}"));
    // Mainnet mode: a non-IS-locked tx mines once it is 600 s old, then
    // confirm it in one block (the e2e scenario-3 pace).
    let o = xtask_regtest("mocktime", &["700"]);
    assert!(
        o.status.success(),
        "mocktime 700 failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let mine_addr = str_of(
        &wallet
            .rpc("getnewaddress", &[])
            .unwrap_or_else(|e| panic!("getnewaddress (coinbase): {e}")),
    );
    wallet
        .rpc("generatetoaddress", &[json!(1), json!(&mine_addr)])
        .unwrap_or_else(|e| panic!("generatetoaddress: {e}"));
    let tx_info = wallet
        .rpc("gettransaction", &[json!(paid_txid.to_display_hex())])
        .unwrap_or_else(|e| panic!("gettransaction: {e}"));
    assert!(
        tx_info["confirmations"].as_u64().unwrap_or(0) >= 1,
        "the payment must confirm before the invalidate (info: {tx_info})"
    );
    // P4-A2-F1: settle before the second sync — all 5 env nodes share
    // the 127.0.0.1 /16, so the §5.3 cap lets the sync pick any 2 of
    // them; every node must hold the payment block first.
    settle_tip(&nodes, tip1.height + 1);
    let tip2 = net
        .headers()
        .unwrap_or_else(|e| panic!("headers (post-payment): {e}"));
    assert_eq!(
        tip2.height,
        tip1.height + 1,
        "exactly one new block (the payment block)"
    );
    assert!(tip2.forked_at.is_none());
    let blockhash = str_of(
        &wallet
            .rpc("getblockhash", &[json!(tip2.height)])
            .unwrap_or_else(|e| panic!("getblockhash: {e}")),
    );

    // ---- 3. invalidate on the whole mesh: the tip falls one block ------
    let o = xtask_regtest("invalidate", &[&blockhash]);
    assert!(
        o.status.success(),
        "invalidate failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(
        height_of(&nodes[0]),
        Ok(tip2.height - 1),
        "the mesh tip must have rolled back one block"
    );

    // A NEW process (empty TipState, same chain dir): the pre-sync
    // getheaders probe detects the fork — an empty reply from a peer
    // below the stored tip names the fork at that peer's height — and
    // the unanimous votes (≥2) follow it: truncate the store, set
    // forked_at.
    drop(net);
    let net2 = LiveNet::new(Chain::Regtest, &dir, endpoints.clone(), None)
        .unwrap_or_else(|e| panic!("LiveNet::new (restart): {e}"));
    let tip3 = net2
        .headers()
        .unwrap_or_else(|e| panic!("headers (restarted): {e}"));
    assert_eq!(
        tip3.height,
        tip2.height - 1,
        "the restarted process must settle at the mesh tip"
    );
    assert_eq!(
        tip3.forked_at,
        Some(tip2.height - 1),
        "invalidate moves forked_at"
    );

    // The store was truncated: the invalidated header is gone, its
    // parent (the fork block) remains.
    let mut store = Store::open(&dir).unwrap_or_else(|e| panic!("reopen store: {e}"));
    assert!(
        store.read_header(tip2.height).is_none(),
        "the invalidated header must be dropped from the store"
    );
    assert!(
        store.read_header(tip2.height - 1).is_some(),
        "the fork block must remain in the store"
    );
    store.close().unwrap();

    // ---- 4. reconsider: the nodes reconnect the block, the tip returns -
    let o = xtask_regtest("reconsider", &[&blockhash]);
    assert!(
        o.status.success(),
        "reconsider failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    drop(net2);
    let net3 = LiveNet::new(Chain::Regtest, &dir, endpoints.clone(), None)
        .unwrap_or_else(|e| panic!("LiveNet::new (restart 2): {e}"));
    let tip4 = net3
        .headers()
        .unwrap_or_else(|e| panic!("headers (restarted 2): {e}"));
    assert_eq!(
        tip4.height, tip2.height,
        "reconsider brings the old tip back"
    );
    assert!(tip4.forked_at.is_none(), "an extension is not a fork");

    // Full-mode restore: the `_restore` drop guard (P4-A2-F1) runs it on
    // every exit, panic included.
    let _ = std::fs::remove_dir_all(&dir);
    println!(
        "live reorg across restart ok: {} → {} → {} (forked_at {:?}) → {} (forked_at none)",
        tip1.height, tip2.height, tip3.height, tip3.forked_at, tip4.height
    );
}

/// P4F-11 (PLAN §5.10; findings 016 + 021): a fork is followed only
/// after its headers are SHOWN by the voting peers, pass `validate_batch`,
/// and carry MORE work above the fork point than ours — a vote without
/// headers never moves the store, and a less-work branch doesn't either.
///
/// The fork point is the harness's ChainLock height `t` (the env's tip at
/// bring-up): a competing branch BELOW a ChainLock-locked height is
/// unreachable — the honest nodes permanently mark conflicting headers
/// there (`AcceptBlockHeader: … marked conflicting`), even with spork 19
/// off — so the branch must run THROUGH the locked block. Sync in full
/// mode, then mainnet mode (spork 19 off → the pre-mined blocks and the
/// branch carry no new locks), pre-mine two blocks (mesh tip `t+2`),
/// then invalidate block `t+1` on TWO of the five nodes and mine one
/// branch block on one of them. The branch shows its headers (two `Fork`
/// votes clear the quorum) but is strictly less work above the fork
/// point (1 new block vs the 2 stored) → NO follow: the store keeps its
/// tip `t+2`, `forked_at` stays `None`, the old `t+1` header remains.
/// Extend the branch to 4 blocks above the fork point: the honest three
/// reorg behind it (more work wins for everyone), and the verified branch
/// now carries more work → FOLLOW: the store truncates at `t`,
/// `forked_at` = `Some(t)`, and the sync extends onto the branch (`t+4`).
#[test]
fn fork_follow_requires_verified_more_work() {
    let _lock = lock_live();
    let Some((nodes, mock_time)) = skip_if_no_env() else {
        return;
    };
    let _restore = RestoreFullMode(mock_time);
    let dir = fresh_dir();
    let endpoints: Vec<(String, u16)> = nodes
        .iter()
        .map(|n| ("127.0.0.1".to_string(), n.p2p_port))
        .collect();
    let wallet = nodes
        .iter()
        .find(|n| n.idx == 0)
        .cloned()
        .unwrap_or_else(|| panic!("no node (0) in env"));
    let n1 = nodes
        .iter()
        .find(|n| n.idx == 1)
        .cloned()
        .unwrap_or_else(|| panic!("no node (1) in env"));

    // ---- 1. sync to the harness tip (full mode) -------------------------
    let net = LiveNet::new(Chain::Regtest, &dir, endpoints.clone(), None)
        .unwrap_or_else(|e| panic!("LiveNet::new: {e}"));
    let tip1 = net.headers().unwrap_or_else(|e| panic!("headers: {e}"));
    assert!(tip1.forked_at.is_none(), "a first sync has no fork");
    let t = tip1.height;
    assert!(t >= 10, "the harness chain must be long enough (t={t})");

    // ---- 2. mainnet mode, pre-mine two blocks (no new locks) ------------
    let o = xtask_regtest("mode", &["mainnet"]);
    assert!(
        o.status.success(),
        "mode mainnet failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let o = xtask_regtest("mine", &["2"]);
    assert!(
        o.status.success(),
        "mine 2 failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    settle_tip(&nodes, t + 2);
    // Extend the store to the new tip first (a plain extension — all
    // peers agree): the work comparison below measures against what is
    // STORED above the fork point, which must include both pre-mined
    // blocks.
    let tip1b = net
        .headers()
        .unwrap_or_else(|e| panic!("headers (pre-mine extension): {e}"));
    assert_eq!(tip1b.height, t + 2, "the pre-mine extension reaches t+2");
    assert!(tip1b.forked_at.is_none(), "an extension is not a fork");
    let orig_t1p = str_of(
        &wallet
            .rpc("getblockhash", &[json!(t + 1)])
            .unwrap_or_else(|e| panic!("getblockhash: {e}")),
    );

    // ---- 3. a 1-block branch on two of the five nodes -------------------
    // (invalidating the block ABOVE the ChainLock height: below it the
    // honest mesh would reject the branch as conflicting — Core pins the
    // locked prefix even with spork 19 off.)
    for node in [&n1, &wallet] {
        let hash = str_of(
            &node
                .rpc("getblockhash", &[json!(t + 1)])
                .unwrap_or_else(|e| panic!("getblockhash: {e}")),
        );
        node.rpc("invalidateblock", &[json!(&hash)])
            .unwrap_or_else(|e| panic!("invalidateblock {hash} on node {}: {e}", node.idx));
    }
    assert_eq!(
        height_of(&wallet),
        Ok(t),
        "the branch node must roll back to the fork point t"
    );
    let mine_addr = str_of(
        &wallet
            .rpc("getnewaddress", &[])
            .unwrap_or_else(|e| panic!("getnewaddress: {e}")),
    );
    wallet
        .rpc("generatetoaddress", &[json!(1), json!(&mine_addr)])
        .unwrap_or_else(|e| panic!("generatetoaddress: {e}"));
    assert_eq!(height_of(&wallet), Ok(t + 1), "the branch tip is t+1");
    let branch_t1p = str_of(
        &wallet
            .rpc("getblockhash", &[json!(t + 1)])
            .unwrap_or_else(|e| panic!("getblockhash: {e}")),
    );
    assert_ne!(branch_t1p, orig_t1p, "the branch's t+1 differs from ours");
    // Node 1 picks the branch up over p2p.
    let waited = Instant::now();
    while height_of(&n1).unwrap_or(t) != t + 1 {
        assert!(
            waited.elapsed() < Duration::from_secs(30),
            "node 1 did not pick up the branch within 30 s"
        );
        std::thread::sleep(Duration::from_millis(500));
    }

    // Less work above the fork point (1 branch block vs the 2 stored) →
    // no follow, even though two peers show the branch's headers.
    let tip2 = net
        .headers()
        .unwrap_or_else(|e| panic!("headers (less-work branch): {e}"));
    assert_eq!(
        tip2.height,
        t + 2,
        "a less-work branch must not move the store"
    );
    assert!(
        tip2.forked_at.is_none(),
        "a less-work branch sets no forked_at"
    );
    {
        let mut store = Store::open(&dir).unwrap_or_else(|e| panic!("store: {e}"));
        let stored_t1p = store
            .read_header(t + 1)
            .unwrap_or_else(|| panic!("stored t+1 header missing"));
        assert_eq!(
            stored_t1p.hash().to_display_hex(),
            orig_t1p,
            "the less-work branch must not replace the stored t+1"
        );
        store.close().unwrap();
    }

    // ---- 4. extend the branch: more work wins ---------------------------
    wallet
        .rpc("generatetoaddress", &[json!(3), json!(&mine_addr)])
        .unwrap_or_else(|e| panic!("generatetoaddress: {e}"));
    assert_eq!(height_of(&wallet), Ok(t + 4), "the branch tip is now t+4");
    // The honest three reorg behind the branch (4 blocks vs 2 above the
    // fork point); wait for the whole mesh to agree.
    settle_tip(&nodes, t + 4);

    let tip3 = net
        .headers()
        .unwrap_or_else(|e| panic!("headers (more-work branch): {e}"));
    assert_eq!(
        tip3.height,
        t + 4,
        "the verified more-work branch must be followed"
    );
    assert_eq!(
        tip3.forked_at,
        Some(t),
        "the fork point is t (the ChainLock height)"
    );
    {
        let mut store = Store::open(&dir).unwrap_or_else(|e| panic!("store: {e}"));
        let stored_t1p = store
            .read_header(t + 1)
            .unwrap_or_else(|| panic!("the branch's t+1 header must be stored"));
        assert_eq!(
            stored_t1p.hash().to_display_hex(),
            branch_t1p,
            "the store must sit on the branch"
        );
        assert!(
            store.read_header(t).is_some(),
            "the shared fork point (the ChainLock block) remains in the store"
        );
        store.close().unwrap();
    }

    let _ = std::fs::remove_dir_all(&dir);
    println!(
        "fork follow ok: less-work branch refused at t+2, more-work branch followed to {t_plus4} (forked_at {t})",
        t_plus4 = t + 4
    );
}

#[test]
fn live_mempool_full_mode() {
    let _lock = lock_live();
    let Some((nodes, _mock_time)) = skip_if_no_env() else {
        return;
    };
    ensure_env_up();
    // The env must be full mode: spork 2 (InstantSend) is the gate that
    // makes a funded tx lock. A sibling may have left it in mainnet, so
    // force it back before funding (this also re-signs the spork with a
    // fresh timestamp).
    let o = xtask_regtest("mode", &["full"]);
    assert!(
        o.status.success(),
        "mode full failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let faucet = nodes
        .iter()
        .find(|n| n.idx == 0)
        .cloned()
        .expect("no controller (node 0) in env");

    // 1. A fresh watched address; `fund` pays it and returns only once
    //    the IS lock has formed (the harness waits for `instantlock`).
    let (addr, h160) = new_watched_address(&faucet);
    let o = xtask_regtest("fund", &[&addr, "1.0"]);
    let out = String::from_utf8_lossy(&o.stdout).to_string();
    assert!(
        o.status.success(),
        "fund failed: {out}{}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(
        out.contains("instantlock=True"),
        "full-mode fund must return with a formed lock: {out}"
    );
    let paid =
        Hash256::from_display_hex(&stdout_txid(&out)).unwrap_or_else(|e| panic!("fund txid: {e}"));
    eprintln!("funded+locked {paid} → {addr}");

    // 1b. `fund` returned once the IS lock formed — i.e. once the quorum
    //     MEMBERS held the tx. The faucet's relay to the other smartnodes
    //     rides its frozen-clock trickle, so settle the propagation: the
    //     two filter peers (peers 0 and 1 of the smartnodes) must both
    //     hold the tx before the one-shot call, or only one relay shows.
    //     Reload the env first: `fund` advanced the mock clock (its last
    //     bump is persisted in the env json).
    let (nodes, mock_t) = load_env().expect("load env json (post fund)");
    assert!(
        wait_tx_on_smartnodes(
            &nodes,
            &paid.to_display_hex(),
            mock_t,
            Duration::from_secs(45)
        ),
        "the funded tx must reach every smartnode's mempool before the mempool call"
    );

    // 2. A FRESH LiveNet over the smartnodes only, on a fresh chain dir.
    //    Node 0 (controller) is deliberately excluded: a non-smartnode's
    //    `mempool` reply rides a Poisson trickle driven by the frozen mock
    //    clock (net_processing.cpp:4557), so it would sit silent and the
    //    watched tx would be Seen from one peer instead of two.
    let endpoints: Vec<(String, u16)> = nodes
        .iter()
        .filter(|n| n.role == "smartnode")
        .map(|n| ("127.0.0.1".to_string(), n.p2p_port))
        .collect();
    assert!(
        endpoints.len() >= 2,
        "need ≥2 smartnode endpoints: {endpoints:?}"
    );
    let dir = fresh_dir();
    let net = LiveNet::new(Chain::Regtest, &dir, endpoints, None)
        .unwrap_or_else(|e| panic!("LiveNet::new: {e}"));

    // Headers to the tip + the spork phase (stores spork 2's CURRENT
    // state — active in full mode, which arms the watcher's verifier).
    let tip = net.headers().unwrap_or_else(|e| panic!("headers: {e}"));
    net.sporks().unwrap_or_else(|e| panic!("sporks: {e}"));

    // 3. The one-shot mempool over the single watched hash160.
    let watch = WatchSet {
        hash160s: vec![h160],
        outpoints: Vec::new(),
    };
    let started = Instant::now();
    let events = net
        .mempool(&watch)
        .unwrap_or_else(|e| panic!("mempool: {e}"));
    let elapsed = started.elapsed();

    // 4. The funded+locked tx was relayed by a filter peer (the two-peer
    //    split puts element 0 on peers 0 and 1) and its VERIFIED isdlock
    //    arrived — announced by the `mempool` reply itself
    //    (net_processing.cpp:4572-4577), not by the pre-funding relay.
    let seen = max_seen_peers(&events, &paid);
    // A second `Seen` event fires only while the tx is still Unverified;
    // step() drains peer 0 first, so its tx and then its isdlock land
    // before peer 1's tx data — the verified lock already ends the
    // Unverified state (PLAN §5.9), so ≥1 peer plus Locked is settled.
    assert!(
        seen >= 1,
        "the funded tx must be Seen from at least 1 peer (got {seen}; events: {events:?})"
    );
    assert!(
        saw_lock(&events, &paid),
        "a VERIFIED lock must arrive for the funded tx (events: {events:?})"
    );
    let _ = std::fs::remove_dir_all(&dir);
    println!(
        "live mempool (full mode): tip {}, {} events in {}s; paid {paid} seen from {} peers, locked",
        tip.height,
        events.len(),
        elapsed.as_secs_f32(),
        seen
    );
}

// ---------------------------------------------------------------------------
// (P3-B4-8) one-shot `mempool`, `mode mainnet`: Seen from 2 peers, no
// Locked, settles within the 20 s cap
// ---------------------------------------------------------------------------

#[test]
fn live_mempool_mode_mainnet() {
    let _lock = lock_live();
    let Some((_nodes, _mock_time)) = skip_if_no_env() else {
        return;
    };
    ensure_env_up();
    // Switch to mainnet mode: sporks 2 (InstantSend) and 19 (ChainLocks)
    // go off — the "mainnet today" spork state.
    let o = xtask_regtest("mode", &["mainnet"]);
    assert!(
        o.status.success(),
        "mode mainnet failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    // Reload: the mode switch bumped the harness mock clock, so the env
    // json's `mocktime` moved and the bump loop must start from it.
    let (nodes, mock_t0) = load_env().expect("load env json (post mode switch)");
    let faucet = nodes
        .iter()
        .find(|n| n.idx == 0)
        .cloned()
        .expect("no controller (node 0) in env");

    // 1. A fresh watched address; pay it DIRECTLY — the harness `fund`
    //    would burn 60 s waiting for an IS lock that mainnet mode never
    //    forms (the mempool_regtest (b) choice).
    let (addr, h160) = new_watched_address(&faucet);
    let paid = Hash256::from_display_hex(&str_of(
        &faucet
            .rpc("sendtoaddress", &[json!(&addr), json!(1.0)])
            .unwrap_or_else(|e| panic!("sendtoaddress: {e}")),
    ))
    .unwrap_or_else(|e| panic!("txid hex: {e}"));
    eprintln!("paid {paid} → {addr} (mainnet mode: no lock expected)");

    // 2. The faucet is not a smartnode, so ITS outgoing tx inv rides the
    //    Poisson trickle driven by the frozen mock clock (the same
    //    settle as full mode's 1b): advance it until the tx lands in
    //    every smartnode's mempool — only then will the filter peers'
    //    `mempool` replies list it.
    assert!(
        wait_tx_on_smartnodes(
            &nodes,
            &paid.to_display_hex(),
            mock_t0,
            Duration::from_secs(45)
        ),
        "the paid tx must reach every smartnode's mempool before the mempool call"
    );
    eprintln!("paid tx {paid} is in every smartnode's mempool");

    // 3. A FRESH LiveNet over the smartnodes only (same fSendTrickle
    //    reason as the full-mode test), fresh chain dir.
    let endpoints: Vec<(String, u16)> = nodes
        .iter()
        .filter(|n| n.role == "smartnode")
        .map(|n| ("127.0.0.1".to_string(), n.p2p_port))
        .collect();
    assert!(
        endpoints.len() >= 2,
        "need ≥2 smartnode endpoints: {endpoints:?}"
    );
    let dir = fresh_dir();
    let net = LiveNet::new(Chain::Regtest, &dir, endpoints, None)
        .unwrap_or_else(|e| panic!("LiveNet::new: {e}"));
    let tip = net.headers().unwrap_or_else(|e| panic!("headers: {e}"));
    // Spork phase stores spork 2's CURRENT (off) state: the watcher runs
    // with InstantSend off — no verifier, lock frames ignored, nothing
    // may wait.
    net.sporks().unwrap_or_else(|e| panic!("sporks: {e}"));

    // 4. The one-shot mempool. With nothing to verify it must settle on
    //    the quiet window well inside the 20 s hard cap.
    let watch = WatchSet {
        hash160s: vec![h160],
        outpoints: Vec::new(),
    };
    let started = Instant::now();
    let events = net
        .mempool(&watch)
        .unwrap_or_else(|e| panic!("mempool: {e}"));
    let elapsed = started.elapsed();

    // 5. P4-A2-F3: on regtest the mempool phase dials the supplied
    //    endpoints directly instead of §5.3's per-/16-capped ordering — a
    //    single-/16 harness has no /16 diversity to order or cap, and
    //    capping it at two peers would hand F26's two-peer single-share
    //    split the wheel, relaying the payment from exactly one peer so
    //    no relay could ever reach Pending (e2e scenario 2). With ≥3
    //    peers the usual two-of-N split puts the watched h160 on TWO of
    //    them, so the paid tx is Seen from exactly two peers (the legacy
    //    two-distinct-peers upgrade — the /16 gate is off on regtest) —
    //    no lost receive, while NO lock is ever verified with InstantSend
    //    off, and the call returned within the cap. (The pre-P4-A2-F3
    //    behaviour asserted Seen from exactly 1 peer under the §5.3 cap;
    //    the two-relay upgrade is still covered by mempool_regtest.)
    let seen = max_seen_peers(&events, &paid);
    assert_eq!(
        seen, 2,
        "two-of-N relay split: the paid tx must be Seen from exactly 2 peers (got {seen}; events: {events:?})"
    );
    assert!(
        !saw_lock(&events, &paid),
        "no lock may be verified in mode mainnet (events: {events:?})"
    );
    assert!(
        elapsed.as_secs_f32() < 21.0,
        "the one-shot mempool must settle within the 20 s cap (took {elapsed:?})"
    );
    let _ = std::fs::remove_dir_all(&dir);

    // 6. Restore the default so later cards see a live-chainlock env
    //    (advances the mock clock past the 10-min maturity window first;
    //    the floor may be stale — the restore bumps monotonically).
    restore_full_mode(mock_t0);

    println!(
        "live mempool (mode mainnet): tip {}, {} events in {}s; paid {paid} seen from {} peers, no lock",
        tip.height,
        events.len(),
        elapsed.as_secs_f32(),
        seen
    );
}

// ---------------------------------------------------------------------------
// P4F-10 — the header target comes from a quorum; empty replies at the tip
// mean "synced"; the pass deadline fires.
// ---------------------------------------------------------------------------

/// Fable F015 card test: a scripted peer announces
/// `starting_height = tip + 100` and serves nothing beyond the real tip.
/// `sync` (the `headers()` pass loop) must reach steady state at the real
/// tip — pre-P4F-10 the announced max was the download target, so the
/// run stalled into `Err(NoSegment)` and never settled.
#[test]
fn liar_announcing_tip_plus_100_keeps_steady_state() {
    let _lock = lock_live();
    let Some((nodes, _mock_time)) = skip_if_no_env() else {
        return;
    };
    let node_tip = height_of(&nodes[0]).unwrap_or_else(|e| panic!("oracle getblockcount: {e}"));
    settle_tip(&nodes, node_tip);

    let dir = fresh_dir();
    let endpoints: Vec<(String, u16)> = nodes
        .iter()
        .map(|n| ("127.0.0.1".to_string(), n.p2p_port))
        .collect();

    // Phase 1: the honest harness cluster — sync to the real tip.
    let net = LiveNet::new(Chain::Regtest, &dir, endpoints.clone(), None)
        .unwrap_or_else(|e| panic!("LiveNet::new: {e}"));
    let tip1 = net.headers().unwrap_or_else(|e| panic!("headers: {e}"));
    assert_eq!(tip1.height, node_tip, "phase 1 syncs to the node tip");

    // Phase 2: add the liar (the `sml_sync` pattern): `starting_height`
    // = tip + 100, every `getheaders` answered with an empty `headers`.
    // The liar sits on a DIFFERENT /16 (127.1.0.0/16 vs the harness's
    // 127.0.0.0/16) so the manager's per-/16 slot policy (2 peers per /16)
    // still gives it a slot — a liar hiding inside the harness /16 behind
    // four honest peers would never get one.
    let liar = ScriptedPeer::on(
        "127.1.0.1",
        node_tip.saturating_add(100) as u32,
        Duration::ZERO,
    );
    let mut eps = endpoints;
    eps.push(liar.addr.clone());
    let net2 = LiveNet::new(Chain::Regtest, &dir, eps, None)
        .unwrap_or_else(|e| panic!("LiveNet::new (liar): {e}"));
    let dat_len = || {
        std::fs::metadata(dir.join("headers.dat"))
            .map(|m| m.len())
            .unwrap_or(0)
    };
    let before = dat_len();
    let tip2 = net2
        .headers()
        .unwrap_or_else(|e| panic!("headers with the liar present (F015): {e}"));
    assert_eq!(
        tip2.height, node_tip,
        "steady state: the liar's inflated height must not move the tip"
    );
    assert_eq!(dat_len(), before, "nothing is stored past the tip");
    assert!(liar.handshake_count() >= 1, "the liar did handshake");

    // A second round on the same net stays put (steady, not flapping).
    let tip3 = net2
        .headers()
        .unwrap_or_else(|e| panic!("headers (second liar round): {e}"));
    assert_eq!(tip3.height, node_tip, "still steady on the next pass");
    assert_eq!(dat_len(), before, "and still nothing new stored");
}

/// Fable F019 card test: the pass loop's deadline must fire. A scripted
/// peer that only speaks 300 ms after each connection outlasts a 100 ms
/// pass deadline: pass 1's handshake crosses the deadline, the driver
/// returns `Deadline`, and the loop's own exit breaks before pass 2 —
/// the peer sees exactly ONE handshake. With the old constant
/// `remaining`, the loop re-handshaked every peer up to
/// `MAX_PASSES = 32` times after the deadline (the finding's repro).
#[test]
fn the_pass_deadline_fires_after_one_pass() {
    let dir = fresh_dir();
    let peer = ScriptedPeer::new(500, Duration::from_millis(300));
    let addr = peer.addr.clone();
    let net = LiveNet::new(Chain::Regtest, &dir, [addr].to_vec(), None)
        .unwrap_or_else(|e| panic!("LiveNet::new: {e}"))
        .with_headers_deadline(Duration::from_millis(100));
    let t0 = Instant::now();
    // No headers can be stored (the peer serves nothing); the result is
    // immaterial — the handshake count is the assertion.
    let _ = net.headers();
    let elapsed = t0.elapsed();
    let n = peer.handshake_count();
    assert_eq!(
        n, 1,
        "exactly one handshake round before the deadline fires (pre-fix: up to 32 passes)"
    );
    assert!(
        elapsed < Duration::from_secs(30),
        "no multi-pass tail after the deadline (took {elapsed:?})"
    );
}

/// P4F-13 card test (Fable F020): a quiet round opens at most one
/// connection per peer. Two scripted peers sit exactly at the stored
/// tip (the empty store's 0, announced as 0). Round 1 probes and then
/// advances (the first round); its header pass REUSES the probe's
/// handshakes (F020: "reuse that round's handshakes") instead of
/// re-dialing every peer. Every later round is quiet — best announced
/// == stored tip: probe only, no header pass, no fork-probe dial. So
/// each peer sees exactly one handshake per round; with the pre-fix
/// pass (always dial on pass 1) round 1 alone would have cost two.
#[test]
fn a_quiet_round_opens_one_connection_per_peer() {
    let dir = fresh_dir();
    let a = ScriptedPeer::new(0, Duration::ZERO);
    let b = ScriptedPeer::new(0, Duration::ZERO);
    // A short pass deadline keeps the test hermetic: the scripted peers
    // serve no base header, so without it the pass would retry peer
    // after peer (5 s fetch timeout each, a fresh dial per retry pass)
    // and the round-1 count would depend on how many retries fit the
    // default deadline. The deadline cuts the single reused pass short
    // (the deadline test's pattern): the handshake count stays the
    // assertion, the result immaterial.
    let net = LiveNet::new(
        Chain::Regtest,
        &dir,
        vec![a.addr.clone(), b.addr.clone()],
        None,
    )
    .unwrap_or_else(|e| panic!("LiveNet::new: {e}"))
    .with_headers_deadline(Duration::from_millis(150));

    // Round 1: the probe (one handshake per peer), then the pass —
    // reused, not re-dialed.
    assert_eq!(
        net.peer_tips().unwrap(),
        Some(0),
        "the peers announce the stored tip (0)"
    );
    // The peers serve no headers above 0, so the pass cannot store any
    // and returns an error — the result is immaterial (the deadline
    // test's shape): the handshake COUNT is the assertion. It reaching
    // the fetch phase is what proves the pass established its
    // connections (reused here, re-dialed pre-fix).
    let _ = net.headers();
    assert_eq!(
        a.round_handshake_count(),
        1,
        "round 1: probe + reused pass = one handshake (pre-fix: two)"
    );
    assert_eq!(
        b.round_handshake_count(),
        1,
        "round 1: probe + reused pass = one handshake (pre-fix: two)"
    );

    // Quiet rounds: best announced == stored tip → probe only.
    for _ in 0..3 {
        assert_eq!(
            net.peer_tips().unwrap(),
            Some(0),
            "a quiet round announces nothing new"
        );
    }
    assert_eq!(
        a.round_handshake_count(),
        4,
        "one handshake per round — no pass or fork re-handshake (peer A)"
    );
    assert_eq!(
        b.round_handshake_count(),
        4,
        "one handshake per round — no pass or fork re-handshake (peer B)"
    );
}

/// P4F-13 (Fable F020): the reuse itself — every `headers` pass that
/// follows a fresh tip probe within the reuse window reuses that
/// round's handshakes on pass 1; repeated passes in the same window
/// (a fork-probe round / driver round in between) open no further
/// connections per peer.
#[test]
fn a_header_pass_reuses_a_fresh_tip_probe() {
    let dir = fresh_dir();
    let a = ScriptedPeer::new(0, Duration::ZERO);
    let b = ScriptedPeer::new(0, Duration::ZERO);
    // Same hermetic deadline as the sibling test: the peers serve no
    // base header, so each pass is cut short instead of retrying peer
    // after peer (a fresh dial per retry pass).
    let net = LiveNet::new(
        Chain::Regtest,
        &dir,
        vec![a.addr.clone(), b.addr.clone()],
        None,
    )
    .unwrap_or_else(|e| panic!("LiveNet::new: {e}"))
    .with_headers_deadline(Duration::from_millis(150));

    assert_eq!(net.peer_tips().unwrap(), Some(0));
    // As in the sibling test: the peers serve nothing, so each pass
    // returns an error — immaterial; the handshake count is the
    // assertion. Every pass here opens no new connection because it
    // reuses the fresh probe's handshakes (within the reuse window).
    let _ = net.headers();
    let _ = net.headers();
    let _ = net.headers();

    assert_eq!(
        a.round_handshake_count(),
        1,
        "three passes after one probe open no further connections (peer A)"
    );
    assert_eq!(
        b.round_handshake_count(),
        1,
        "three passes after one probe open no further connections (peer B)"
    );
}

// ---------------------------------------------------------------------------
// P6-A2b: the steady tip probe — rotating subset, widening, counter
// ---------------------------------------------------------------------------

/// The round's completed handshakes since `prev`, polled until stable —
/// the peer counts its handshake a scheduling tick after the client
/// side's `peer_tips` returns (a condition wait, not a fixed sleep).
fn stable_round_connects(peers: &[ScriptedPeer], prev: &[usize]) -> usize {
    let delta = |peers: &[ScriptedPeer]| -> usize {
        peers
            .iter()
            .enumerate()
            .map(|(i, p)| p.round_handshake_count() - prev[i])
            .sum()
    };
    let mut last = delta(peers);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
        let cur = delta(peers);
        if cur == last {
            return cur;
        }
        last = cur;
    }
    last
}

/// P6-A2b card test (tip half of items 2 + 3): a steady round probes a
/// ROTATING SUBSET of its peers, never all of them. Six scripted peers
/// sit across three loopback /16s (127.0/127.1/127.2 — `pick_slots`'
/// per-/16 cap of two keeps all six in the ordered list) and announce
/// the stored tip (0), so every round is quiet: each one handshakes
/// exactly the 3-window (tip agreement's floor) — 3 connects/round,
/// 36/min over a quiet minute — where BEFORE this card every round
/// re-handshaked all six endpoints (12 × 6 = 72/min). A tip announced
/// by one peer is still detected within its rotation window (at most
/// `len / 3` = 4 rounds here); the round that saw a NEW tip widens the
/// NEXT round to all endpoints, and the round after a QUIET wide round
/// narrows back to the window. Scripted: no regtest env needed.
#[test]
fn steady_tip_probe_rotates_a_subset_and_widens() {
    let dir = fresh_dir();
    // Three loopback /16s × 2 peers: enough diversity to rotate (≥ 2
    // distinct /16 groups), and the per-/16 cap keeps all six slots.
    let mut peers: Vec<ScriptedPeer> = Vec::new();
    for host in ["127.0.0.1", "127.1.0.1", "127.2.0.1"] {
        for _ in 0..2 {
            peers.push(ScriptedPeer::on_height(
                host,
                Arc::new(AtomicU32::new(0)),
                Duration::ZERO,
            ));
        }
    }
    // Distinct seeded scores → a DETERMINISTIC ordered list (score
    // descending, no tie shuffle): peers[0]..peers[5] highest → lowest,
    // so the deviator (peers[5]) sits LAST.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as u32;
    {
        let mut book = SqliteAddressStore::open(&dir.join("chain.sqlite"))
            .unwrap_or_else(|e| panic!("address book open: {e}"));
        let records: Vec<PeerRecord> = peers
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let endpoint = Endpoint {
                    host: p.addr.0.clone(),
                    port: p.addr.1,
                };
                PeerRecord {
                    endpoint,
                    services: 1,
                    score: (peers.len() - i) as f64,
                    first_seen: now,
                    last_handshake: 0,
                    banned_until: None,
                    ban_reason: None,
                }
            })
            .collect();
        book.save(&records)
            .unwrap_or_else(|e| panic!("address book save: {e}"));
    }

    let net = LiveNet::new(
        Chain::Regtest,
        &dir,
        peers.iter().map(|p| p.addr.clone()).collect(),
        None,
    )
    .unwrap_or_else(|e| panic!("LiveNet::new: {e}"));

    // The quiet minute: 12 rounds × the 3-window = 3 connects/round,
    // 36 total. BEFORE P6-A2b every round re-handshaked all six
    // endpoints (12 × 6 = 72).
    let mut prev: Vec<usize> = peers.iter().map(|p| p.round_handshake_count()).collect();
    let mut quiet_total = 0usize;
    for _ in 0..12 {
        assert_eq!(
            net.peer_tips().unwrap(),
            Some(0),
            "a quiet round announces nothing new"
        );
        let round = stable_round_connects(&peers, &prev);
        prev = peers.iter().map(|p| p.round_handshake_count()).collect();
        assert!(
            round <= 3,
            "a quiet round probes the 3-window, not all 6 endpoints (got {round})"
        );
        quiet_total += round;
    }
    assert!(
        quiet_total <= 36,
        "the quiet minute opens ≤ 36 connects (pre-fix: 72 — got {quiet_total})"
    );

    // Detection: the LAST peer in the ordered list announces a tip 7
    // above the stored 0. Its rotation window reaches it within 4
    // rounds; the detecting round is still the NARROW window.
    peers[5].height.store(7, Ordering::SeqCst);
    let mut detected = false;
    for _ in 0..4 {
        let got = net.peer_tips().unwrap();
        let round = stable_round_connects(&peers, &prev);
        prev = peers.iter().map(|p| p.round_handshake_count()).collect();
        if got == Some(7) {
            assert!(!detected, "the tip was detected in an earlier round");
            assert_eq!(round, 3, "the detecting round is the narrow window");
            detected = true;
        } else {
            assert_eq!(got, Some(0), "no new tip yet");
            assert_eq!(round, 3, "the pre-detection rounds are narrow");
        }
    }
    assert!(
        detected,
        "a new tip on one peer is detected within the rotation window (≤ 4 rounds)"
    );

    // The round after a non-quiet one WIDENS: all six endpoints, still
    // seeing the 7 (it is above the stored tip, so the round stays
    // non-quiet and the next one is wide too).
    let got = net.peer_tips().unwrap();
    let round = stable_round_connects(&peers, &prev);
    prev = peers.iter().map(|p| p.round_handshake_count()).collect();
    assert_eq!(got, Some(7), "the widened round still sees the new tip");
    assert_eq!(round, 6, "the widened round probes every endpoint");

    // The deviator falls back to the stored tip: the still-wide round
    // goes QUIET (all 0, in agreement) and narrows the NEXT one back
    // to the window.
    peers[5].height.store(0, Ordering::SeqCst);
    let got = net.peer_tips().unwrap();
    let round = stable_round_connects(&peers, &prev);
    prev = peers.iter().map(|p| p.round_handshake_count()).collect();
    assert_eq!(
        got,
        Some(0),
        "the reset is observed on the still-wide round"
    );
    assert_eq!(
        round, 6,
        "the reset round is wide (the previous one disagreed)"
    );
    let got = net.peer_tips().unwrap();
    let round = stable_round_connects(&peers, &prev);
    assert_eq!(got, Some(0), "back to quiet");
    assert_eq!(
        round, 3,
        "a quiet wide round narrows the next one back to the window"
    );
}

// ---------------------------------------------------------------------------
// P6-A2b2: the mempool step keeps its bloom sessions across rounds
// ---------------------------------------------------------------------------

/// P6-A2b2 (finding 023): a scripted NODE_BLOOM peer for the held-session
/// test: a loopback listener that handshakes every connection, drains
/// `filterload`/`filteradd`, dumps the scripted `initial` txs (plus the
/// relayed one while set) on every `mempool`, serves `getdata` for them,
/// and — once the test sets `relay` — announces that tx by `inv` on the
/// next trickle tick while idle (a relay during the round's drain
/// envelope, like Core's Poisson open). Every accepted handshake counts
/// one CONNECT: the test asserts the held sessions stop reconnecting
/// while they stay up, and that a killed peer reconnects on the next
/// round. Runs scripted (no regtest env), like the P4F-13 test.
struct BloomScriptedPeer {
    addr: (String, u16),
    connects: Arc<AtomicUsize>,
    /// One-shot: closes the open transport (the client's worker sees EOF
    /// → dead). Consumed on fire so a LATER reconnect stays up.
    kill: Arc<AtomicBool>,
    /// Set when the (killed) connection's loop ended — the test polls it
    /// before the reconnecting round (condition-based, ≤ 1 s ticker).
    conn_closed: Arc<AtomicBool>,
    /// A tx to announce by `inv` on the next trickle tick — at most once
    /// per peer (a Core node re-relays only when its filter changes).
    relay: Arc<std::sync::Mutex<Option<RawTx>>>,
}

impl BloomScriptedPeer {
    /// A peer whose initial mempool holds `initial` (dumped on every
    /// `mempool`; the relayed tx joins the list while set).
    fn on(initial: Vec<RawTx>) -> Self {
        let connects = Arc::new(AtomicUsize::new(0));
        let kill = Arc::new(AtomicBool::new(false));
        let conn_closed = Arc::new(AtomicBool::new(false));
        let relay: Arc<std::sync::Mutex<Option<RawTx>>> = Arc::new(std::sync::Mutex::new(None));
        let announced = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel::<std::net::SocketAddr>();
        let count = Arc::clone(&connects);
        let kill_self = Arc::clone(&kill);
        let closed = Arc::clone(&conn_closed);
        let relay_self = Arc::clone(&relay);
        let announced_self = Arc::clone(&announced);
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("peer runtime builds");
            rt.block_on(async move {
                let listener = TcpListener::bind(("127.0.0.1", 0))
                    .await
                    .expect("bind loopback:0");
                let addr = listener.local_addr().expect("local addr");
                tx.send(addr).expect("addr channel open");
                loop {
                    let (stream, _) = listener.accept().await.expect("accept");
                    let cfg = HandshakeConfig {
                        magic: PrimParams::REGTEST.magic,
                        starting_height: 0,
                        services: 0x0004, // NODE_BLOOM — connect requires it
                        ..HandshakeConfig::new(PrimParams::REGTEST.magic)
                    };
                    let mut hs = Handshake::new(Transport::Direct(stream), cfg);
                    match hs.start(Duration::from_secs(10)).await {
                        Ok(_info) => {
                            let mut t = hs.into_inner();
                            count.fetch_add(1, Ordering::SeqCst);
                            let magic = PrimParams::REGTEST.magic;
                            // Core's filterInventoryKnown, per connection:
                            // an announced txid is not re-announced by the
                            // `mempool` dumps until the filter changes
                            // (a fresh filterload resets it — like a fresh
                            // connection here).
                            let mut known: std::collections::HashSet<Hash256> =
                                std::collections::HashSet::new();
                            let mut ticker = tokio::time::interval(Duration::from_secs(1));
                            ticker.set_missed_tick_behavior(
                                tokio::time::MissedTickBehavior::Delay,
                            );
                            loop {
                                tokio::select! {
                                    raw = t.read_frame() => {
                                        let Ok(raw) = raw else { break }; // client closed
                                        let Ok(f) = Frame::decode(&raw) else { continue };
                                        match f.command.as_str() {
                                            // BIP37 filter state — installed; the
                                            // scripted peer keeps its mempool list
                                            // fixed instead.
                                            names::FILTERLOAD | names::FILTERADD | names::VERACK => {}
                                            names::PING => {
                                                if let Ok(
                                                    rl_p2p::payload::Payload::Ping(nonce),
                                                ) = rl_p2p::payload::Payload::decode(
                                                    &f.command,
                                                    &f.payload,
                                                ) {
                                                    let mut e = Encoder::new();
                                                    e.u64(nonce);
                                                    if !send_frame(&mut t, magic, names::PONG, e.finish()).await {
                                                        break;
                                                    }
                                                }
                                            }
                                            names::MEMPOOL => {
                                                let mut invs: Vec<Inv> = Vec::new();
                                                let relay_now =
                                                    relay_self.lock().unwrap().clone();
                                                let mut pool: Vec<&RawTx> =
                                                    initial.iter().collect();
                                                if let Some(t) = relay_now.as_ref() {
                                                    pool.push(t);
                                                }
                                                for t in pool {
                                                    // filterInventoryKnown
                                                    if known.insert(t.txid()) {
                                                        invs.push(Inv {
                                                            inv_type: InvType::Tx,
                                                            hash: t.txid(),
                                                        });
                                                    }
                                                }
                                                if !invs.is_empty() {
                                                    let mut e = Encoder::new();
                                                    InvList(invs).encode(&mut e).unwrap();
                                                    if !send_frame(&mut t, magic, names::INV, e.finish()).await {
                                                        break;
                                                    }
                                                }
                                            }
                                            names::GETDATA => {
                                                if let Ok(
                                                    rl_p2p::payload::Payload::GetData(want),
                                                ) = rl_p2p::payload::Payload::decode(
                                                    &f.command,
                                                    &f.payload,
                                                ) {
                                                    let relay_now = relay_self.lock().unwrap().clone();
                                                    for w in want {
                                                        if w.inv_type != InvType::Tx {
                                                            continue;
                                                        }
                                                        let tx = initial
                                                            .iter()
                                                            .chain(relay_now.iter())
                                                            .find(|t| t.txid() == w.hash)
                                                            .cloned();
                                                        if let Some(tx) = tx {
                                                            let mut e = Encoder::new();
                                                            tx.encode(&mut e).unwrap();
                                                            if !send_frame(&mut t, magic, names::TX, e.finish()).await {
                                                                break;
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                            other => eprintln!("bloom scripted peer: unexpected {other}"),
                                        }
                                    }
                                    _ = ticker.tick() => {
                                        if kill_self.swap(false, Ordering::SeqCst) {
                                            break; // drop t → transport closes → EOF
                                        }
                                        let relay_now = relay_self.lock().unwrap().clone();
                                        if let Some(tx) = relay_now.as_ref() {
                                            let fresh = !announced_self.swap(true, Ordering::SeqCst)
                                                && !known.contains(&tx.txid());
                                            if fresh {
                                                let mut e = Encoder::new();
                                                InvList(vec![Inv {
                                                    inv_type: InvType::Tx,
                                                    hash: tx.txid(),
                                                }])
                                                .encode(&mut e)
                                                .unwrap();
                                                known.insert(tx.txid());
                                                if !send_frame(&mut t, magic, names::INV, e.finish()).await {
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            closed.store(true, Ordering::SeqCst);
                        }
                        Err(e) => eprintln!("bloom scripted peer: handshake failed: {e}"),
                    }
                }
            });
        });
        let addr = rx.recv().expect("peer bound");
        Self {
            addr: (addr.ip().to_string(), addr.port()),
            connects,
            kill,
            conn_closed,
            relay,
        }
    }

    /// Completed handshakes so far — one per (re)connect.
    fn connects(&self) -> usize {
        self.connects.load(Ordering::SeqCst)
    }

    /// Queue the one-shot kill (the open transport closes within the 1 s
    /// trickle tick; a later reconnect is unaffected).
    fn kill(&self) {
        self.kill.store(true, Ordering::SeqCst);
    }

    /// True once the (killed) connection's loop ended.
    fn conn_closed(&self) -> bool {
        self.conn_closed.load(Ordering::SeqCst)
    }
}

/// Write one frame to the scripted peer's transport (`false` on failure —
/// the caller breaks its loop then).
async fn send_frame(t: &mut Transport, magic: [u8; 4], command: &str, payload: Vec<u8>) -> bool {
    let Ok(cmd) = rl_p2p::cmd::Command::new(command) else {
        return false;
    };
    let Ok(frame) = Frame::new(magic, cmd, payload) else {
        return false;
    };
    t.write_frame(&frame).await.is_ok()
}

/// A fake payment to the watched P2PKH (the held-session test's fixture):
/// one input, one 0.5 RTM output paying `h160`, version 1 / type 0.
fn fake_tx(prev_txid: Hash256, h160: [u8; 20]) -> RawTx {
    let mut script = Vec::with_capacity(25);
    script.extend_from_slice(&[0x76, 0xa9, 0x14]);
    script.extend_from_slice(&h160);
    script.extend_from_slice(&[0x88, 0xac]);
    RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: prev_txid,
                vout: 0,
            },
            script_sig: Vec::new(),
            sequence: 0xFFFF_FFFF,
        }],
        outputs: vec![TxOut {
            value: 50_000_000,
            script,
        }],
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

/// P6-A2b2 (finding 023): the mempool step keeps its bloom sessions
/// across rounds — scripted (no regtest env):
///
/// (a) rounds after the first open NO new connects while the sessions
/// stay up;
/// (b) a payment relayed while idle is `Seen` within the same drain
/// envelope as today (the held sessions' installed filters keep relaying
/// it as a trickle `inv`);
/// (c) a killed peer reconnects on the next round, and the survivor's
/// session is never re-dialed.
///
/// On main every round dials fresh peers (connects grow per round); the
/// asserts below fail there.
#[test]
fn mempool_sessions_reuse_across_rounds_and_detect() {
    let dir = fresh_dir();
    // The store: base 1 + ten synthetic headers (the caught-up regtest
    // shape) — the mempool phase's index covers `base..=tip`.
    {
        let mut store = Store::open_cold(&dir, 1).unwrap();
        let mut prev = BlockHash::ZERO;
        for _ in 0..10 {
            let hdr = BlockHeader {
                version: 0x04,
                prev_block: prev,
                merkle_root: BlockHash::ZERO,
                time: 1_700_000_000,
                bits: 0x2000_ffff,
                nonce: 0,
            };
            prev = hdr.hash();
            store.append(&hdr).unwrap();
        }
        store.close().unwrap();
    }
    // Both peers hold the initial payment; tx2 joins a's mempool while
    // the wallet sits idle (the relay scenario).
    let watched = Hash160::from_stored([9u8; 20]);
    let tx1 = fake_tx(Hash256::from_stored([1u8; 32]), [9u8; 20]);
    let tx2 = fake_tx(Hash256::from_stored([2u8; 32]), [9u8; 20]);
    let watch = WatchSet {
        hash160s: vec![watched],
        outpoints: Vec::new(),
    };
    let a = BloomScriptedPeer::on(vec![tx1.clone()]);
    let b = BloomScriptedPeer::on(vec![tx1.clone()]);
    let net = LiveNet::new(
        Chain::Regtest,
        &dir,
        vec![a.addr.clone(), b.addr.clone()],
        None,
    )
    .unwrap_or_else(|e| panic!("LiveNet::new: {e}"));

    let seen_txids = |events: &[MempoolEvent]| -> Vec<Hash256> {
        events
            .iter()
            .filter_map(|e| match e {
                MempoolEvent::Seen { tx, .. } => Some(tx.txid()),
                _ => None,
            })
            .collect()
    };
    let known = |got: &[Hash256]| got.iter().all(|h| *h == tx1.txid() || *h == tx2.txid());

    // Round 1 — a FRESH call dials both peers (the pre-P6-A2b2 shape,
    // still required on a cold start) and sees the initial payment. Both
    // peers deliver it: the first delivery is a `Seen`, the second fires
    // the Verified-upgrade `Seen` again (regtest has no /16 keys, so the
    // legacy any-two-peers rule applies).
    let ev = net
        .mempool(&watch)
        .unwrap_or_else(|e| panic!("mempool round 1: {e}"));
    let got = seen_txids(&ev);
    assert!(
        !got.is_empty() && got.iter().all(|h| *h == tx1.txid()),
        "round 1: only the initial payment, from both peers ({got:?})"
    );
    assert_eq!(a.connects(), 1, "round 1 dials peer a");
    assert_eq!(b.connects(), 1, "round 1 dials peer b");

    // Round 2 — a payment relayed while idle: the HELD sessions surface
    // it inside the same drain envelope WITHOUT reconnecting (a and b
    // keep their round-1 connections; no fresh filterload/mempool).
    *a.relay.lock().unwrap() = Some(tx2.clone());
    let ev = net
        .mempool(&watch)
        .unwrap_or_else(|e| panic!("mempool round 2: {e}"));
    let got = seen_txids(&ev);
    assert_eq!(
        got,
        vec![tx2.txid()],
        "round 2: the idle-relayed payment, once, same envelope"
    );
    assert_eq!(
        a.connects(),
        1,
        "round 2: a stays connected (no re-handshake)"
    );
    assert_eq!(
        b.connects(),
        1,
        "round 2: b stays connected (no re-handshake)"
    );

    // Round 3 — kill peer a: it dies within the 1 s trickle tick, and
    // the round settles on b alone. b's held filter (unchanged) means
    // its confirming rescan re-announces nothing (Core's
    // filterInventoryKnown): the round must surface NO new txid.
    a.kill();
    let ev = net
        .mempool(&watch)
        .unwrap_or_else(|e| panic!("mempool round 3: {e}"));
    let got = seen_txids(&ev);
    assert!(known(&got), "round 3: no unknown tx ({got:?})");
    assert!(
        !got.contains(&tx2.txid()),
        "round 3: the relayed tx is not re-emitted"
    );

    // The killed connection's loop ends within the ticker (≤ ~2 s); the
    // NEXT round then tops the pool up: a reconnects, b holds.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !a.conn_closed() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(a.conn_closed(), "the killed connection closed");
    let ev = net
        .mempool(&watch)
        .unwrap_or_else(|e| panic!("mempool round 4: {e}"));
    let got = seen_txids(&ev);
    assert!(known(&got), "round 4: no unknown tx ({got:?})");
    assert!(
        got.iter().any(|h| *h == tx1.txid()) && got.iter().any(|h| *h == tx2.txid()),
        "round 4: both payments arrive (a's fresh dump; b's rescan re-upgrades tx1)"
    );
    assert!(
        got.len() <= 3,
        "round 4: one event per delivery, plus the upgrade"
    );
    assert_eq!(a.connects(), 2, "round 4: the killed peer reconnects");
    assert_eq!(b.connects(), 1, "round 4: b's session survived every round");
}

// ---------------------------------------------------------------------------
// P6-A2s — startup overlap: the finality fetches run alongside the
// tip-window gate and are applied only after it passes
// ---------------------------------------------------------------------------

/// P6-A2s: the finality fetches (spork burst + best clsig) run
/// alongside the pass's tip-window gate and are CONSUMED by the spork
/// and chainlock phases after it returns: through the relay peer the
/// wallet syncs the real node's chain, and the whole startup sends
/// exactly ONE `getsporks` and ONE `mempool` — both from the prefetch
/// — whose relayed (real node) results are what get applied. A broken
/// or missing prefetch would cost a second round trip each.
#[test]
fn startup_overlap_fetches_run_alongside_the_gate() {
    let _lock = lock_live();
    let Some((nodes, _mock_time)) = skip_if_no_env() else {
        return;
    };
    // Env hygiene: an earlier live test on this shared env can leave the
    // mock clock more than two hours ahead of the tip — then Core
    // treats node 0 as still in initial block download and SILENTLY
    // ignores getheaders (net_processing.cpp:3016). Mine one block at
    // the current mocktime and wait for the node to report out of IBD.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let info = nodes[0]
            .rpc("getblockchaininfo", &[])
            .unwrap_or_else(|e| panic!("IBD guard getblockchaininfo: {e}"));
        if info["initialblockdownload"].as_bool() != Some(true) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "env node 0 stuck in initial block download"
        );
        let addr = nodes[0]
            .rpc("getnewaddress", &[])
            .unwrap_or_else(|e| panic!("IBD guard getnewaddress: {e}"));
        nodes[0]
            .rpc("generatetoaddress", &[json!(1), json!(addr)])
            .unwrap_or_else(|e| panic!("IBD guard generatetoaddress: {e}"));
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let dir = fresh_dir();
    let node_tip = height_of(&nodes[0]).unwrap_or_else(|e| panic!("oracle getblockcount: {e}"));
    settle_tip(&nodes, node_tip);
    // The wallet talks ONLY to the scripted peer; everything header-
    // related is relayed to node 1 — a harness smartnode: Core
    // (net_processing.cpp:4523) trickle-gates the mempool reply for
    // non-smartnode peers (Poisson INVENTORY_BROADCAST_INTERVAL), so the
    // clsig fetch would time out against node 0, the plain wallet node.
    let peer = ScriptedPeer::on_relay(
        "127.0.0.1",
        node_tip as u32,
        ("127.0.0.1".to_string(), nodes[1].p2p_port),
    );
    let net = LiveNet::new(Chain::Regtest, &dir, vec![peer.addr.clone()], None)
        .unwrap_or_else(|e| panic!("LiveNet::new: {e}"));

    // 1. Full sync through the relay (the pass's gate verifies the
    //    node's real blocks).
    let tip = net.headers().unwrap_or_else(|e| panic!("headers: {e}"));
    assert_eq!(
        tip.height, node_tip,
        "headers must reach the node's tip (node {node_tip}, synced {})",
        tip.height
    );

    // 2. Spork phase: consumes the prefetch (NO fresh getsporks).
    net.sporks().unwrap_or_else(|e| panic!("sporks: {e}"));
    let mut store = Store::open(&dir).unwrap_or_else(|e| panic!("reopen store: {e}"));
    // Core spork.h:37 — SPORK_2_INSTANTSEND_ENABLED = 10001 (the harness
    // default leaves it on; the relayed burst carries it signed).
    let spork2 = rl_spv::sporks::stored_value(store.db(), 10001)
        .unwrap_or_else(|e| panic!("stored_value(10001): {e}"));
    assert!(
        spork2.is_some(),
        "spork 2 must be stored (the relayed set, applied after the gate)"
    );
    store.close().unwrap();

    // 3. Chainlock phase: consumes the prefetched clsig (NO fresh mempool).
    let lock = net
        .chainlock(tip.height)
        .unwrap_or_else(|e| panic!("chainlock: {e}"));
    assert!(
        lock.height.is_some(),
        "a clsig must exist (the relayed node chainlocks its tip)"
    );
    assert!(lock.live, "chainlock must report live: true");

    // The overlap pin: each fetch happened exactly ONCE — from the
    // prefetch that ran alongside the gate. A fresh fetch (prefetch
    // missing, stale, or dropped) would make either count two.
    assert_eq!(
        peer.getsporks_count(),
        1,
        "exactly one GETSPORKS: the prefetch was consumed (a fresh fetch would make two)"
    );
    assert_eq!(
        peer.mempool_count(),
        1,
        "exactly one MEMPOOL: the prefetched clsig was consumed (a fresh fetch would make two)"
    );
}

/// P6-A2s: a run that fails to verify its tip drops what its prefetch
/// fetched — nothing from it may outlive the failure. The pass against
/// a serving-nothing peer stores nothing, the deadline fires and the
/// run errors; the prefetch fired once during it, and the spork phase
/// then does a FRESH getsporks (count 1 -> 2) instead of consuming the
/// dropped prefetch.
#[test]
fn a_failing_pass_drops_the_prefetch() {
    let dir = fresh_dir();
    let peer = ScriptedPeer::new(500, Duration::ZERO);
    let net = LiveNet::new(Chain::Regtest, &dir, vec![peer.addr.clone()], None)
        .unwrap_or_else(|e| panic!("LiveNet::new: {e}"))
        .with_headers_deadline(Duration::from_millis(500));
    // No valid headers can be stored: the pass makes no progress, the
    // deadline fires, the run fails.
    let r = net.headers();
    assert!(
        r.is_err(),
        "no progress against a serving-nothing peer: {r:?}"
    );
    // The prefetch fired during the pass (its GETSPORKS landed).
    for _ in 0..40 {
        if peer.getsporks_count() >= 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        peer.getsporks_count(),
        1,
        "the prefetch fired once during the failed run"
    );
    // The failed run discarded it: the spork phase does a fresh fetch
    // (a second GETSPORKS) rather than consuming the dropped result.
    let _ = net.sporks();
    assert_eq!(
        peer.getsporks_count(),
        2,
        "the failed run's prefetch was dropped — a fresh GETSPORKS went out"
    );
}
