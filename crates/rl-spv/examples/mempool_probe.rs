//! `mempool_probe` — mainnet read-only latency probe for the one-shot
//! mempool phase (P4-A5).
//!
//! Watches a set of busy public addresses. A reference loop polls a local
//! fully-synced node's read-only RPC (`getrawmempool`, `getrawtransaction`,
//! `getblock`) every second and records, per transaction that pays a
//! watched address, WHEN THE NODE HAD IT (first sight in its mempool, plus
//! the node's own `time` field) and when it got mined. The probe loop runs
//! the production one-shot mempool phase ([`LiveNet::mempool`]) back to
//! back — exactly what each sync does (fresh peer connections per round,
//! filterload, the `mempool` dump, trickle relay, quiet window / hard
//! cap) — and stamps each delivered event with its round.
//!
//! Per relevant tx the report says:
//!   * `t_node`  — first sight in the reference node's mempool (epoch s),
//!   * `claimed` — the node's own arrival timestamp (`time` field),
//!   * `seen`  — round number that delivered the full copy (that round
//!     already held the tx = "within one sync"),
//!   * `delay_lo` / `delay_hi` — `t_round_start − t_node` /
//!     `t_round_end − t_node`: the event batch arrives at round end, so
//!     the true delivery sits between the two,
//!   * `peers` — peer indexes that delivered it (an element lives on
//!     exactly two of the four peers; element i ⇒ peers `i mod 4` and
//!     `(i + 1) mod 4`, so a miss on both while the peers stayed healthy
//!     pins the relay itself).
//!
//! Read-only by construction: the probe only issues read RPCs to the
//! local node and standard SPV messages (version / filterload / mempool /
//! getdata) to public peers. It never broadcasts anything.
//!
//! Arguments:
//!   --addresses FILE    one watched address per line (default: the
//!                       embedded busy set below)
//!   --node-rpc HOST:PORT  reference node (default 127.0.0.1:18776)
//!   --cookie PATH        its .cookie (default ~/.cache/raptor-lite/
//!                        p0-04-node/.cookie)
//!   --peers HOST:PORT...  P2P endpoints (default: the embedded mainnet
//!                        seeds, first four)
//!   --duration SECS      run length (default 3600)
//!   --poll-secs N        reference poll period (default 1)
//!   --out FILE           also append per-round/per-tx JSONL here
//!
//! Output (stdout): one JSON object:
//!   {watch, rounds, duration_s, tip_start, tip_end, txs_relevant,
//!    txs_seen, within_one_sync, cross_round:{n, median_lo, worst_lo},
//!    missed:{n, list}, never_seen_relevant, rpc_errors}
//! Exit code 0 iff at least 20 relevant txs were observed and none was
//! missed while the node held it in a round (a miss or a sample shortfall
//! exits 1 — operational, reported in the summary).

#![allow(clippy::unwrap_used, clippy::expect_used)] // probe helpers panic on failure (clippy.toml intent)

use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rl_primitives::address::Address;
use rl_primitives::hash::Hash160;
use rl_primitives::network::{Chain, Params};
use rl_spv::bloom::policy::WatchSet;
use rl_spv::live::LiveNet;
use rl_spv::mempool::MempoolEvent;
use rl_spv::scan::scanner::p2pkh_hash160;

/// Busy mainnet addresses (P2PKH), picked from the most active 5000
/// blocks of the tip (heights 1461075..1466074, ~170 h, 2026-10-28..11-05;
/// 5080 non-coinbase txs, 0.50 tx/min network-wide).
/// `RJcfSBJTEfQhUHAgb6rgMkogrh51s6tZuQ` is the busiest single receiver in
/// that window (745 incoming ≈ one per 13 min); the rest are the next
/// most-receiving addresses — together they catch ~56% of all payments
/// (≈ one every 3–4 min), which keeps the sample flowing.
/// `--addresses` overrides.
const DEFAULT_ADDRESSES: &[&str] = &[
    "RJcfSBJTEfQhUHAgb6rgMkogrh51s6tZuQ",
    "RUBp21BRKd83sD3bqbCsaQrxWpoooZyGPh",
    "RTCfgvfBGwzPTRQ4Edb5P14Y6bzcGpBar8",
    "RXvMDtkWGvQ9ofmCc9uWKUmYjEmgT2819Q",
    "RVtsdbrxwVAuW5aNC7eREJkYorhacFUDu8",
    "RCpXgQniFwx6j5weKUBsLq7WqHaP53Mgr4",
    "RP9yW3oM6t6NoEKGhWfa2hvVRwHJ6oSBmy",
    "RQwDA7Tw3S2bkfJjSZ2AjLxP6TsJZ3AmWQ",
    "RNa4G2HaEJB9uaHVSGCDSfwAnuprvbsb6h",
    "RG3wNUz3U9Z67zacGooT1VsThW8oJrY3zK",
    "RJ2eYoZZdo92q1zcPEXvAxdAz5oqWdU71Q",
    "RBi8RCnaj77awpMmAjVegFJEeb9PJfx53K",
    "RHZe7SRsCKA2TBc1GQjvQPCm3CwJQviMnb",
    "RKct4wS3UghpUkiEnHiXS6ihQPSvx6ATiu",
    "RFbhnbioPrXwcczEj9NczDBJn71w94G6MD",
];

const DEFAULT_NODE_RPC: &str = "127.0.0.1:18776";
const DEFAULT_COOKIE: &str = ".cache/raptor-lite/p0-04-node/.cookie";
/// The committed mainnet seed list (repo-relative; the check runs from
/// the repo root — resolve via the crate manifest dir either way).
const SEEDS: &str = "../rl-p2p/seeds/mainnet.json";
const MIN_RELEVANT: u64 = 20;

// ------------------------------------------------------------------ utils

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn base64(s: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in s.chunks(3) {
        let b = [
            c[0],
            c.get(1).copied().unwrap_or(0),
            c.get(2).copied().unwrap_or(0),
        ];
        out.push(T[(b[0] >> 2) as usize] as char);
        out.push(T[((b[0] & 3) << 4 | b[1] >> 4) as usize] as char);
        out.push(if c.len() > 1 {
            T[((b[1] & 15) << 2 | b[2] >> 6) as usize] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            T[(b[2] & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let nib = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(s.len() / 2);
    for pair in s.as_bytes().chunks(2) {
        out.push(nib(pair[0])? << 4 | nib(pair[1])?);
    }
    Some(out)
}

struct Args {
    addresses_file: Option<PathBuf>,
    node_rpc: String,
    cookie: Option<PathBuf>,
    peers: Vec<String>,
    duration: u64,
    poll_secs: u64,
    out: Option<PathBuf>,
}

fn parse_args(args: &[String]) -> Args {
    let mut a = Args {
        addresses_file: None,
        node_rpc: DEFAULT_NODE_RPC.to_string(),
        cookie: None,
        peers: Vec::new(),
        duration: 3600,
        poll_secs: 1,
        out: None,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--addresses" => {
                i += 1;
                a.addresses_file = Some(PathBuf::from(&args[i]));
            }
            "--node-rpc" => {
                i += 1;
                a.node_rpc = args[i].clone();
            }
            "--cookie" => {
                i += 1;
                a.cookie = Some(PathBuf::from(&args[i]));
            }
            "--peers" => {
                i += 1;
                a.peers.push(args[i].clone());
            }
            "--duration" => {
                i += 1;
                a.duration = args[i].parse().unwrap();
            }
            "--poll-secs" => {
                i += 1;
                a.poll_secs = args[i].parse().unwrap();
            }
            "--out" => {
                i += 1;
                a.out = Some(PathBuf::from(&args[i]));
            }
            other => panic!("unknown argument: {other}"),
        }
        i += 1;
    }
    a
}

// ------------------------------------------------------------- RPC client

/// Minimal JSON-RPC over HTTP for the read-only reference node (no
/// external deps: std TCP + one POST per call).
struct Rpc {
    host: String,
    port: u16,
    auth: String,
}

impl Rpc {
    fn new(node_rpc: &str, cookie: &Path) -> Result<Rpc, String> {
        let (host, port) = node_rpc
            .rsplit_once(':')
            .ok_or_else(|| format!("--node-rpc needs host:port: {node_rpc}"))?;
        let raw = std::fs::read(cookie).map_err(|e| format!("cookie {}: {e}", cookie.display()))?;
        let cred = String::from_utf8_lossy(&raw);
        let cred = cred.trim();
        Ok(Rpc {
            host: host.to_string(),
            port: port.parse().unwrap(),
            auth: format!("Basic {}", base64(cred.as_bytes())),
        })
    }

    fn call(&self, method: &str, params: serde_json::Value) -> Result<serde_json::Value, String> {
        let body = format!(
            "{{\"jsonrpc\":\"1.0\",\"id\":1,\"method\":\"{}\",\"params\":{}}}",
            method, params
        );
        let addr = (self.host.as_str(), self.port)
            .to_socket_addrs()
            .map_err(|e| format!("resolve {}: {e}", self.host))?
            .next()
            .ok_or_else(|| format!("no addr for {}", self.host))?;
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
            .map_err(|e| format!("connect {}: {e}", self.host))?;
        // A wedged read must never hang the poller forever.
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .map_err(|e| e.to_string())?;
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| e.to_string())?;
        let req = format!(
            "POST / HTTP/1.1\r\nHost: {}\r\nAuthorization: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            self.host,
            self.auth,
            body.len(),
            body
        );
        stream
            .write_all(req.as_bytes())
            .map_err(|e| e.to_string())?;
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&buf);
        let json_start = text
            .find('{')
            .ok_or_else(|| "no JSON in RPC response".to_string())?;
        let v: serde_json::Value = serde_json::from_slice(text[json_start..].as_bytes())
            .map_err(|e| format!("RPC JSON: {e}"))?;
        if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
            return Err(err.to_string());
        }
        Ok(v["result"].clone())
    }
}

// ------------------------------------------------------------ shared state

#[derive(Default, Clone)]
struct NodeTx {
    /// First sight in the reference node's mempool (epoch s).
    t_first: f64,
    /// The node's own arrival timestamp (`getrawtransaction.time`).
    t_claimed: Option<f64>,
    /// Pays a watched hash160 (index into the watch list).
    relevant: Option<usize>,
    /// `tx.type` (0 normal, 5 coinbase, ≥6 special/CoinJoin).
    tx_type: i64,
    /// Mined per the reference (epoch s / height).
    mined_at: Option<f64>,
    mined_height: Option<u64>,
    /// Our side: the round that delivered the full copy + its peers.
    seen_round: Option<u64>,
    seen_peers: Vec<usize>,
    /// Detail fetch done at least once (Ok) — stops the retry loop.
    fetched: bool,
    /// Detail fetch attempts (capped so a permanently unfetchable tx —
    /// e.g. pruned from the node's view — can't re-fire an RPC each poll).
    attempts: u32,
}

#[derive(Default)]
struct RoundRec {
    t_start: f64,
    t_end: f64,
}

#[derive(Default)]
struct Ring {
    node_txs: BTreeMap<String, NodeTx>,
    rounds: Vec<RoundRec>,
    tip_height: u64,
    /// First height the mining walk covers (set at start so the walk
    /// never reaches into history).
    walked_from: Option<u64>,
    /// Heights already walked this run (reorg dedupe).
    walked: HashSet<u64>,
    rpc_errors: u64,
    /// Per-method failure counts + one sample message each (diagnostic).
    rpc_err_detail: std::collections::HashMap<String, (u64, String)>,
}

// ------------------------------------------------------------------ poller

/// One detail fetch: (claimed arrival time [mempool-only], tx type,
/// watched-address index) or the failure message.
type FetchRes = Result<(Option<f64>, i64, Option<usize>), String>;

/// Reference loop: every `poll`, diff the node's mempool, fetch details
/// for new entries, and walk new tip blocks for mining attribution.
fn spawn_poller(
    rpc: Arc<Rpc>,
    ring: Arc<Mutex<Ring>>,
    watch_hashes: Arc<Vec<Hash160>>,
    poll: Duration,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        loop {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            tick(&rpc, &ring, &watch_hashes);
            thread::sleep(poll);
        }
    })
}

fn tick(rpc: &Rpc, ring: &Mutex<Ring>, watch_hashes: &[Hash160]) {
    let t = now();
    // 1. Mempool diff (one RPC; failures counted, not fatal).
    let mempool: Vec<String> = match rpc.call("getrawmempool", serde_json::Value::Null) {
        Ok(v) if v.is_array() => v
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap().to_string())
            .collect(),
        other => {
            let msg = match &other {
                Ok(v) => format!("non-array result: {v}"),
                Err(e) => e.clone(),
            };
            let mut g = ring.lock().unwrap();
            g.rpc_errors += 1;
            record_rpc_err(&mut g.rpc_err_detail, "getrawmempool", &msg);
            return;
        }
    };

    // 2. Register new txids; pick the ones still needing details.
    let pending: Vec<String> = {
        let mut g = ring.lock().unwrap();
        for id in &mempool {
            if !g.node_txs.contains_key(id) {
                g.node_txs.insert(
                    id.clone(),
                    NodeTx {
                        t_first: t,
                        ..Default::default()
                    },
                );
            }
        }
        g.node_txs
            .iter()
            .filter(|(_, n)| !n.fetched && n.attempts < 3)
            .map(|(id, _)| id.clone())
            .take(24)
            .collect()
    };

    // 3. Fetch details OUTSIDE the lock (RPC latency must not stall the
    //    main loop's round stamps).
    let fetched: Vec<(String, FetchRes)> = pending
        .iter()
        .map(|id| (id.clone(), fetch_one(rpc, id, watch_hashes)))
        .collect();
    let mut g = ring.lock().unwrap();
    for (id, res) in fetched {
        let Some(n) = g.node_txs.get_mut(&id) else {
            continue;
        };
        match res {
            Ok((claimed, tx_type, relevant)) => {
                if claimed.is_some() {
                    n.t_claimed = claimed;
                }
                n.tx_type = tx_type;
                if relevant.is_some() {
                    n.relevant = relevant;
                }
                n.fetched = true;
                n.attempts += 1;
            }
            Err(msg) => {
                g.rpc_errors += 1;
                record_rpc_err(&mut g.rpc_err_detail, "getrawtransaction", &msg);
                if let Some(n) = g.node_txs.get_mut(&id) {
                    n.attempts += 1;
                }
            }
        }
    }
    // 4. Tip walk target.
    if let Ok(info) = rpc.call("getblockchaininfo", serde_json::Value::Null) {
        let h = info["blocks"].as_u64().unwrap_or(0);
        if h > g.tip_height {
            g.tip_height = h;
        }
        if g.walked_from.is_none() {
            g.walked_from = Some(h);
        }
    }
    let (from, to) = match (g.walked_from, g.tip_height) {
        (Some(f), t) => (f.max(*g.walked.iter().max().unwrap_or(&0)) + 1, t),
        _ => (0, 0),
    };
    drop(g);

    if to > from {
        walk_blocks(rpc, ring, from..=to, t);
    }
}

/// One `getrawtransaction` (verbose): arrival time (mempool entries only —
/// Raptoreum's verbose output carries no `time` for mined txs), tx type,
/// and whether a vout pays a watched hash160 (index). The relevance scan
/// runs regardless of the `time` field — a mined-tx response is still
/// fully decodable.
fn fetch_one(
    rpc: &Rpc,
    id: &str,
    watch_hashes: &[Hash160],
) -> Result<(Option<f64>, i64, Option<usize>), String> {
    let v = match rpc.call("getrawtransaction", serde_json::json!([id, 1])) {
        Ok(v) => v,
        Err(e) => return Err(format!("call: {e}")),
    };
    let claimed = v.get("time").and_then(|x| x.as_i64()).map(|c| c as f64);
    let tx_type = v.get("type").and_then(|x| x.as_i64()).unwrap_or(0);
    let mut relevant: Option<usize> = None;
    if let Some(vouts) = v.get("vout").and_then(|x| x.as_array()) {
        for vo in vouts {
            let spk = vo["scriptPubKey"]["hex"]
                .as_str()
                .and_then(hex_decode)
                .and_then(|s| p2pkh_hash160(&s));
            let i = spk.and_then(|spk| watch_hashes.iter().position(|w| *w == spk));
            if let Some(i) = i {
                relevant = Some(i);
            }
        }
    }
    Ok((claimed, tx_type, relevant))
}
/// Record one RPC failure for the per-method histogram (keep a sample msg).
fn record_rpc_err(
    detail: &mut std::collections::HashMap<String, (u64, String)>,
    method: &str,
    msg: &str,
) {
    let e = detail
        .entry(method.to_string())
        .or_insert((0, msg.to_string()));
    e.0 += 1;
}

/// Fetch each unwalked block in the range and stamp the txs it mines.
fn walk_blocks(rpc: &Rpc, ring: &Mutex<Ring>, range: std::ops::RangeInclusive<u64>, t: f64) {
    let end = *range.end();
    let mut next = *range.start();
    while next <= end {
        {
            let g = ring.lock().unwrap();
            if g.walked.contains(&next) {
                next += 1;
                continue;
            }
        }
        let bh = rpc.call("getblockhash", serde_json::json!([next]));
        let blk = bh.as_ref().ok().and_then(|bh| {
            rpc.call("getblock", serde_json::json!([bh.as_str().unwrap(), 2]))
                .ok()
        });
        if let Some(blk) = blk {
            let block_time = blk
                .get("time")
                .and_then(|x| x.as_i64())
                .map(|x| x as f64)
                .unwrap_or(t);
            let ids: Vec<String> = blk
                .get("tx")
                .and_then(|x| x.as_array())
                .map(|txs| {
                    txs.iter()
                        .filter_map(|tx| tx.get("txid").and_then(|x| x.as_str()).map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let mut g = ring.lock().unwrap();
            for id in ids {
                if let Some(n) = g.node_txs.get_mut(&id)
                    && n.mined_at.is_none()
                {
                    n.mined_at = Some(block_time);
                    n.mined_height = Some(next);
                }
            }
            g.walked.insert(next);
        } else {
            // Height not served (reorg gap): stop walking this pass; the
            // next tip change retries from the same floor.
            break;
        }
        next += 1;
    }
}

// -------------------------------------------------------------------- main

fn main() -> std::process::ExitCode {
    let args = parse_args(&std::env::args().skip(1).collect::<Vec<_>>());

    // Watched addresses.
    let addr_lines: Vec<String> = match &args.addresses_file {
        Some(p) => std::fs::read_to_string(p)
            .unwrap()
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(String::from)
            .collect(),
        None => DEFAULT_ADDRESSES.iter().map(|s| s.to_string()).collect(),
    };
    let params = Params::for_chain(Chain::Mainnet);
    let mut hashes: Vec<Hash160> = Vec::new();
    for line in &addr_lines {
        let addr =
            Address::parse(line, &params).unwrap_or_else(|e| panic!("bad address {line}: {e:?}"));
        match addr {
            Address::P2pkh(h) => hashes.push(h),
            other => panic!("only P2PKH is filterable here: {other:?}"),
        }
    }
    if hashes.len() < 2 {
        panic!("need at least 2 watched addresses");
    }

    // Reference node.
    let cookie = args.cookie.unwrap_or_else(|| {
        Path::new(&std::env::var("HOME").unwrap())
            .join(DEFAULT_COOKIE)
            .to_path_buf()
    });
    let rpc = Arc::new(Rpc::new(&args.node_rpc, &cookie).expect("reference node"));
    let tip0 = rpc
        .call("getblockchaininfo", serde_json::Value::Null)
        .unwrap();
    eprintln!(
        "[probe] reference node {} tip {} {}",
        args.node_rpc, tip0["blocks"], tip0["bestblockhash"]
    );

    // P2P endpoints (default: the seed list, first four).
    let seeds_path = Path::new(env!("CARGO_MANIFEST_DIR")).join(SEEDS);
    let eps: Vec<(String, u16)> = if args.peers.is_empty() {
        let seeds: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&seeds_path).unwrap()).unwrap();
        let arr = seeds
            .get("seeds")
            .and_then(|s| s.as_array())
            .cloned()
            .or_else(|| seeds.as_array().cloned())
            .unwrap_or_default();
        arr.iter()
            .take(4)
            .map(|s| {
                (
                    s.get("host").and_then(|h| h.as_str()).unwrap().to_string(),
                    s.get("port").and_then(|p| p.as_u64()).unwrap() as u16,
                )
            })
            .collect()
    } else {
        args.peers
            .iter()
            .map(|s| {
                let (host, port) = s.rsplit_once(':').unwrap();
                (host.to_string(), port.parse().unwrap())
            })
            .collect()
    };
    if eps.len() < 2 {
        panic!("need at least 2 P2P endpoints (got {:?})", eps);
    }
    eprintln!("[probe] peers: {:?}", eps);
    eprintln!(
        "[probe] watching {} addresses (primary {}), {} s run",
        hashes.len(),
        addr_lines.first().unwrap(),
        args.duration
    );

    // Fresh header store for this run (the mempool phase needs stored
    // headers from the newest checkpoint up). Headers are loaded once,
    // up front; every round then opens its OWN LiveNet over the same
    // store dir so a round that stalls on a dead peer (no connect
    // timeout in `TcpScanPeer`) can never hold the main loop hostage —
    // each round runs in its own worker thread with a wall-clock budget
    // and a fresh net it exclusively owns.
    let store_dir = std::env::temp_dir().join(format!("mempool-probe-{}", std::process::id()));
    std::fs::create_dir_all(&store_dir).unwrap();
    {
        let net0 = LiveNet::new(Chain::Mainnet, &store_dir, eps.clone(), None)
            .expect("LiveNet (header phase)");
        let tip = net0.headers().expect("header phase");
        eprintln!(
            "[probe] headers to {} ({})",
            tip.height,
            tip.hash.to_display_hex()
        );
    }

    let ring = Arc::new(Mutex::new(Ring::default()));
    let stop = Arc::new(AtomicBool::new(false));
    let poller = spawn_poller(
        Arc::clone(&rpc),
        Arc::clone(&ring),
        Arc::new(hashes.clone()),
        Duration::from_secs(args.poll_secs.max(1)),
        Arc::clone(&stop),
    );

    let watch = WatchSet {
        hash160s: hashes,
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    };
    let t0 = now();
    let deadline = t0 + args.duration as f64;
    let mut round = 0u64;
    let mut stalled_rounds = 0u64;
    let mut out_file = args
        .out
        .as_ref()
        .map(|p| std::fs::File::create(p).expect("out file"));
    // A round that takes longer than this is treated as stalled (one of
    // the seed peers went dark mid-connect) and dropped; the thread and
    // its net leak, the run continues.
    let round_budget = Duration::from_secs(90);
    while now() < deadline {
        round += 1;
        let rs = now();
        let (tx, rx) = std::sync::mpsc::channel();
        let eps_c = eps.clone();
        let sd = store_dir.clone();
        let wt = watch.clone();
        let _worker = thread::spawn(move || {
            let res = (|| -> Result<Vec<MempoolEvent>, String> {
                let net =
                    LiveNet::new(Chain::Mainnet, &sd, eps_c, None).map_err(|e| e.to_string())?;
                net.mempool(&wt).map_err(|e| e.to_string())
            })();
            let _ = tx.send(res);
        });
        let events: Option<Vec<MempoolEvent>> = match rx.recv_timeout(round_budget) {
            Ok(Ok(ev)) => Some(ev),
            Ok(Err(e)) => {
                eprintln!("[probe] round {round}: {e} — waiting 5 s");
                std::thread::sleep(Duration::from_secs(5));
                // Record the (empty) round so `round` stays aligned with
                // the `rounds` vec — seen_round indexes into it.
                let re2 = now();
                let mut g = ring.lock().unwrap();
                g.rounds.push(RoundRec {
                    t_start: rs,
                    t_end: re2,
                });
                continue;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                stalled_rounds += 1;
                eprintln!(
                    "[probe] round {round}: no result after {:?} (dead peer mid-connect?) — dropping",
                    round_budget
                );
                None
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                stalled_rounds += 1;
                eprintln!("[probe] round {round}: worker died — dropping");
                None
            }
        };
        let re = now();
        let Some(events) = events else {
            // Record the gap so the report shows the hole.
            let mut g = ring.lock().unwrap();
            g.rounds.push(RoundRec {
                t_start: rs,
                t_end: re,
            });
            if let Some(f) = &mut out_file {
                let _ = writeln!(
                    f,
                    "{}",
                    serde_json::json!({ "kind": "round", "round": round, "stalled": true, "t_start": rs, "t_end": re })
                );
            }
            continue;
        };
        let mut n_new = 0usize;
        {
            let mut g = ring.lock().unwrap();
            for ev in &events {
                match ev {
                    MempoolEvent::Seen { tx, peers, .. } => {
                        let id = tx.txid().to_display_hex();
                        if let Some(n) = g.node_txs.get_mut(&id) {
                            if n.seen_round.is_none() {
                                n.seen_round = Some(round);
                                n.seen_peers = peers.clone();
                                n_new += 1;
                            }
                        } else {
                            // Delivered before the poller saw it in the
                            // node's mempool (sub-second race): stamp it
                            // at this round's start.
                            g.node_txs.insert(
                                id,
                                NodeTx {
                                    t_first: rs,
                                    seen_round: Some(round),
                                    seen_peers: peers.clone(),
                                    ..Default::default()
                                },
                            );
                        }
                    }
                    MempoolEvent::Locked { .. } => {}
                    MempoolEvent::Gone { txid, .. } => {
                        if let Some(n) = g.node_txs.get_mut(&txid.to_display_hex())
                            && n.mined_at.is_none()
                        {
                            n.mined_at = Some(re);
                        }
                    }
                }
            }
            g.rounds.push(RoundRec {
                t_start: rs,
                t_end: re,
            });
        }
        if let Some(f) = &mut out_file {
            let line = serde_json::json!({
                "kind": "round",
                "round": round,
                "t_start": rs,
                "t_end": re,
                "events": events.len(),
                "seen_new": n_new,
            });
            writeln!(f, "{}", line).expect("out write");
            f.flush().expect("out flush");
        }
        eprintln!(
            "[probe] round {round}: {:.1}s, {} events ({} new)",
            re - rs,
            events.len(),
            n_new
        );
    }

    stop.store(true, Ordering::Relaxed);
    let _ = poller.join();

    // ---------------------------------------------------------------- stats
    let t_end = now();
    let g = ring.lock().unwrap();
    let relevant: Vec<(String, NodeTx)> = g
        .node_txs
        .iter()
        .filter(|(_, n)| n.relevant.is_some())
        .map(|(id, n)| (id.clone(), n.clone()))
        .collect();
    let mut seen_within = 0u64;
    let mut cross_delays: Vec<f64> = Vec::new();
    let mut missed: Vec<(String, f64, Option<f64>)> = Vec::new();
    let mut never_seen = 0u64;
    for (id, n) in &relevant {
        match n.seen_round {
            Some(r) => {
                let rec = &g.rounds[(r - 1) as usize];
                // "Within one sync": the node already held the tx when
                // round r ran (and had not mined it before the round
                // started).
                let held_during =
                    n.t_first < rec.t_end && n.mined_at.map(|m| m > rec.t_start).unwrap_or(true);
                if held_during {
                    seen_within += 1;
                } else {
                    cross_delays.push((rec.t_start - n.t_first).max(0.0));
                }
            }
            None => {
                never_seen += 1;
                if let Some(m) = n.mined_at {
                    // In the mempool, mined, never delivered to us: went
                    // straight to Confirmed in our view.
                    missed.push((id.clone(), n.t_first, Some(m)));
                } else if n.t_first + 120.0 < t_end {
                    // Still unconfirmed, held by the node for 2 min,
                    // never seen.
                    missed.push((id.clone(), n.t_first, None));
                }
            }
        }
    }
    cross_delays.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median_lo = cross_delays
        .get(cross_delays.len() / 2)
        .copied()
        .unwrap_or(0.0);
    let worst_lo = cross_delays.last().copied().unwrap_or(0.0);

    let summary = serde_json::json!({
        "watch": addr_lines,
        "duration_s": (t_end - t0).round(),
        "tip_start": tip0["blocks"].as_u64(),
        "tip_end": g.tip_height,
        "rounds": g.rounds.len(),
        "txs_in_mempool_total": g.node_txs.len(),
        "txs_relevant": relevant.len(),
        "txs_seen": relevant.iter().filter(|(_, n)| n.seen_round.is_some()).count(),
        "within_one_sync": seen_within,
        "cross_round_seen": cross_delays.len(),
        "cross_round_median_lo_s": (median_lo * 10.0).round() / 10.0,
        "cross_round_worst_lo_s": (worst_lo * 10.0).round() / 10.0,
        "missed_while_held": missed.len(),
        "missed_list": missed,
        "never_seen_relevant": never_seen,
        "stalled_rounds": stalled_rounds,
        "rpc_errors": g.rpc_errors,
        "rpc_error_by_method": g
            .rpc_err_detail
            .iter()
            .map(|(m, (c, _))| serde_json::json!({ "method": m, "count": c }))
            .collect::<Vec<_>>(),
        "rpc_error_samples": g
            .rpc_err_detail
            .iter()
            .map(|(m, (_, s))| format!("{m}: {}", &s[..s.len().min(160)]))
            .collect::<Vec<_>>(),
    });
    println!("{}", serde_json::to_string_pretty(&summary).unwrap());
    if let Some(f) = &mut out_file {
        let _ = writeln!(
            f,
            "{}",
            serde_json::json!({ "kind": "summary", "summary": summary })
        );
    }

    // Per-tx detail (stderr, compact) for the commit-body report.
    for (id, n) in &relevant {
        eprintln!(
            "[probe] tx {} type={} t_node={:.0} claimed={:?} seen_round={:?} peers={:?} mined={:?}@{:?}",
            id,
            n.tx_type,
            n.t_first,
            n.t_claimed,
            n.seen_round,
            n.seen_peers,
            n.mined_at,
            n.mined_height
        );
    }

    std::fs::remove_dir_all(&store_dir).ok();

    let ok = (relevant.len() as u64) >= MIN_RELEVANT && missed.is_empty();
    if !ok {
        eprintln!(
            "[probe] sample: {} relevant (need {MIN_RELEVANT}), missed {missed:?}",
            relevant.len()
        );
    }
    if ok {
        std::process::ExitCode::SUCCESS
    } else {
        std::process::ExitCode::FAILURE
    }
}
