#![forbid(unsafe_code)]
//! `gen_checkpoints` — the P2-A5-2 build-time generator for
//! `crates/rl-spv/checkpoints_mainnet.json` (PLAN §3.15 / §5.11, spec 15).
//!
//! Pipeline (each phase is resumable from its artifacts in `--dir`):
//!
//! 0. **Step 0** — one TCP connect + `server.version` test each to the
//!    ElectrumX servers (`x1/x2.raptoreum.com:50001` by default). If all are
//!    down the binary exits non-zero and says so (the card then blocks
//!    `dependency`); no source substitution happens here.
//! 1. Freeze the tip (local Core RPC `getblockchaininfo`) and pick the newest
//!    10,000-grid checkpoint at or below it as the fetch target.
//! 2. **Source 1 (P2P)** — walk headers 0..=target with A1's stack
//!    (`getheaders`, single-element cursor locator, zero stop; 2,000/batch),
//!    persisting every 80-byte header to `raw_p2p.bin` as it arrives.
//! 3. **Source 2 (ElectrumX)** — the same range from the minimal TCP
//!    JSON-RPC client ([`rl_spv::electrumx`]) to `raw_electrum.bin`, rotating
//!    servers on give-up.
//! 4. **Cross-verify** — byte-equality of the two sources, linkage against
//!    genesis, and the DGW bad-diffbits check over the whole chain
//!    ([`rl_spv::gen_checkpoints`]), then the slow **full GhostRider PoW pass
//!    once at build time** over every header (rayon pool, resumable).
//! 5. Build the table (10,000 grid + Core's off-grid checkpoint heights),
//!    assert Core's list ⊆ table, cross-check every row against a
//!    `getblockhash` call on the local Core node (~150 calls — an independent
//!    third check, not a firehose), embed the 60 headers preceding the newest
//!    checkpoint (DGW window warm at sync start, PLAN §5.4), write the table +
//!    provenance to `--out`, and round-trip it through
//!    [`rl_spv::gen_checkpoints::MainnetTable::from_json`].
//!
//! Exit codes: 0 = wrote `--out`; 1 = general failure; 2 = step 0 found all
//! ElectrumX servers down; 3 = a header failed full PoW verification.
//!
//! Unit tests live in `tests/gen_checkpoints.rs` (fixtures only — no network).
//! This binary is the card-time real-network step.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rayon::prelude::*;
use rl_p2p::cmd::Command;
use rl_p2p::discovery::{GetHeaders, Inv, InvType};
use rl_p2p::framing::Frame;
use rl_p2p::payload::Payload;
use rl_p2p::peer::handshake::{Handshake, HandshakeConfig};
use rl_p2p::peer::transport::{Endpoint, Proxy, Transport, connect};
use rl_primitives::block::{BlockHash, BlockHeader};
use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};
use rl_primitives::network::Params;
use serde_json::{Value, json};

use rl_spv::chain::hashes::wire_to_display;
use rl_spv::electrumx::{self, ElectrumClient};
use rl_spv::gen_checkpoints as gencheck;
use rl_spv::pow::PowParams;
use rl_spv::pow::verify::pow_within_target;
use rl_spv::store::checkpoints;

/// Table spacing (blocks per row) — the card's 10,000.
const SPACING: u64 = 10_000;
/// Core's `MAX_HEADERS_RESULTS` — max headers in one `getheaders` reply.
const MAX_HEADERS_RESULTS: usize = 2000;
/// DGW warm-window size embedded before the newest checkpoint (PLAN §5.4).
const PRE_HEADERS: u64 = 60;

fn usage() -> String {
    "usage: gen_checkpoints --seeds PATH --out PATH [--dir PATH] \
     [--electrum HOST:PORT ...] [--rpc URL] [--cookie PATH] \
     [--pow-threads N] [--progress-secs N] [--skip-pow]
  --seeds PATH        seed list file, one host[:port] per line (port 10226
                      defaults; mainnet peers only — the port rule is 10226)
  --out PATH          where to write the checkpoints JSON (owned by the card)
  --dir PATH          work dir for raw_*.bin + state.json (default:
                      ~/.cache/raptor-lite/gen-checkpoints)
  --electrum H:P      ElectrumX server; repeatable (default: x1.raptoreum.com:50001
                      x2.raptoreum.com:50001)
  --rpc URL           local Core RPC (default http://127.0.0.1:18776)
  --cookie PATH       RPC auth cookie (default ~/.cache/raptor-lite/p0-04-node/.cookie)
  --pow-threads N     rayon pool size for the full PoW pass (default: all cores)
  --progress-secs N   PoW progress line cadence in seconds (default 30)
  --skip-pow         debugging only: skip the full GhostRider PoW pass"
        .into()
}

#[derive(Debug)]
struct Args {
    seeds: PathBuf,
    out: PathBuf,
    dir: PathBuf,
    electrum: Vec<(String, u16)>,
    rpc: String,
    cookie: PathBuf,
    pow_threads: usize,
    progress_secs: u64,
    skip_pow: bool,
    help: bool,
}

fn expand_home(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(p)
}

fn parse_args(argv: &[String]) -> Result<Args, String> {
    let mut a = Args {
        seeds: PathBuf::new(),
        out: PathBuf::new(),
        dir: expand_home("~/.cache/raptor-lite/gen-checkpoints"),
        electrum: vec![
            ("x1.raptoreum.com".into(), 50001u16),
            ("x2.raptoreum.com".into(), 50001u16),
        ],
        rpc: "http://127.0.0.1:18776".into(),
        cookie: expand_home("~/.cache/raptor-lite/p0-04-node/.cookie"),
        pow_threads: std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4),
        progress_secs: 30,
        skip_pow: false,
        help: false,
    };
    let mut i = 0;
    while i < argv.len() {
        let arg = argv[i].clone();
        let mut next = || {
            i += 1;
            argv.get(i)
                .cloned()
                .ok_or_else(|| format!("missing value for {arg}"))
        };
        match arg.as_str() {
            "--seeds" => a.seeds = expand_home(&next()?),
            "--out" => a.out = expand_home(&next()?),
            "--dir" => a.dir = expand_home(&next()?),
            "--electrum" => {
                let ep = seed_endpoint(&next()?)?;
                a.electrum.push((ep.host.clone(), ep.port));
            }
            "--rpc" => a.rpc = next()?,
            "--cookie" => a.cookie = expand_home(&next()?),
            "--pow-threads" => {
                a.pow_threads = next()?.parse().map_err(|e| format!("--pow-threads: {e}"))?
            }
            "--progress-secs" => {
                a.progress_secs = next()?
                    .parse()
                    .map_err(|e| format!("--progress-secs: {e}"))?
            }
            "--skip-pow" => a.skip_pow = true,
            "--help" | "-h" => {
                println!("{}", usage());
                a.help = true;
                break;
            }
            other => return Err(format!("unknown argument `{other}`\n{}", usage())),
        }
        i += 1;
    }
    if a.seeds.as_os_str().is_empty() {
        return Err(format!("--seeds is required\n{}", usage()));
    }
    if a.out.as_os_str().is_empty() {
        return Err(format!("--out is required\n{}", usage()));
    }
    if a.pow_threads == 0 {
        return Err("--pow-threads must be >= 1".into());
    }
    Ok(a)
}

/// `host` or `host:port` → Endpoint (port defaults to the mainnet P2P port).
fn seed_endpoint(line: &str) -> Result<Endpoint, String> {
    let line = line.trim();
    match line.rsplit_once(':') {
        Some((host, port)) => {
            let port: u16 = port
                .parse()
                .map_err(|e| format!("seed `{line}` port: {e}"))?;
            Ok(Endpoint::new(host, port))
        }
        None => Ok(Endpoint::new(line, Params::MAINNET.ports.p2p)),
    }
}

fn log(msg: &str) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let _ = writeln!(std::io::stdout(), "[{ts}] {msg}");
    let _ = std::io::stdout().flush();
}

// ---------------------------------------------------------------------------
// Resumable state
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct State {
    /// Frozen fetch target (newest grid checkpoint at run start).
    target: u64,
    /// Tip height from the local node at run start.
    tip_height: u64,
    /// Tip hash (display) from the local node at run start.
    tip_hash: String,
    /// Local node subversion (provenance).
    core_node: String,
    /// PoW pass resume point (heights below this verified).
    pow_done: u64,
    /// Set once the full verification (agreement + linkage + DGW + PoW) is done.
    verified: bool,
    /// Provenance: ElectrumX banners seen during the run.
    electrum_banners: Vec<String>,
    /// Provenance: P2P peers used (host:port).
    p2p_peers: Vec<String>,
}

impl State {
    fn path(dir: &Path) -> PathBuf {
        dir.join("state.json")
    }

    fn load(dir: &Path) -> Option<Self> {
        serde_json::from_str(&std::fs::read_to_string(Self::path(dir)).ok()?).ok()
    }

    fn save(&self, dir: &Path) {
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(Self::path(dir), s);
        }
    }
}

/// The number of complete 80-byte records in a raw file.
fn raw_height(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len() / 80).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Minimal Core JSON-RPC over plain HTTP (localhost only, cookie auth)
// ---------------------------------------------------------------------------

mod rpc {
    use super::*;

    const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    /// Standard base64 (with padding) — hand-rolled so the binary needs no
    /// extra dependency for one header line.
    pub fn b64(data: &[u8]) -> String {
        let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
        for chunk in data.chunks(3) {
            let b = [
                chunk[0],
                chunk.get(1).copied().unwrap_or(0),
                chunk.get(2).copied().unwrap_or(0),
            ];
            out.push(B64[(b[0] >> 2) as usize] as char);
            out.push(B64[((b[0] & 3) << 4 | (b[1] >> 4)) as usize] as char);
            out.push(if chunk.len() > 1 {
                B64[((b[1] & 15) << 2 | (b[2] >> 6)) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                B64[(b[2] & 63) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    pub struct Rpc {
        url: String,
        user: String,
        pass: String,
    }

    impl Rpc {
        pub fn from_cookie(url: &str, cookie_path: &Path) -> Result<Self, String> {
            let cookie = std::fs::read_to_string(cookie_path)
                .map_err(|e| format!("cannot read RPC cookie {cookie_path:?}: {e}"))?;
            let (user, pass) = cookie
                .trim()
                .split_once(':')
                .ok_or_else(|| "RPC cookie is not `user:pass`".to_string())?;
            Ok(Self {
                url: url.to_string(),
                user: user.to_string(),
                pass: pass.to_string(),
            })
        }

        /// Build the full HTTP request string for one RPC call (pure —
        /// unit-tested byte-exact so a string-literal line continuation can
        /// never smuggle extra bytes into the header block).
        pub fn build_request(host: &str, port: u16, auth: &str, body: &str) -> String {
            format!(
                "POST / HTTP/1.1\r\nHost: {host}:{port}\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }

        fn addr(&self) -> Result<(String, u16), String> {
            let rest = self
                .url
                .strip_prefix("http://")
                .ok_or_else(|| format!("{}: only http:// is supported", self.url))?;
            let (host, port) = rest
                .rsplit_once(':')
                .ok_or_else(|| format!("{}: expected host:port", self.url))?;
            let port: u16 = port
                .parse()
                .map_err(|e| format!("{}: port: {e}", self.url))?;
            Ok((host.to_string(), port))
        }

        /// One JSON-RPC call (fresh TCP connection each time — the local node
        /// is close enough that keep-alive buys nothing for ~150 calls).
        /// Transient transport errors (connect refused, dropped read/write,
        /// empty body) are retried with backoff — a node under load can drop
        /// a connection (one run died on a single getblockchaininfo blip);
        /// protocol-level replies (HTTP status, rpc error) are never retried.
        pub fn call(&self, method: &str, params: Value) -> Result<Value, String> {
            let (host, port) = self.addr()?;
            let body = json!({
                "jsonrpc": "1.0",
                "id": "gen-checkpoints",
                "method": method,
                "params": params,
            })
            .to_string();
            let auth = format!(
                "Basic {}",
                b64(format!("{}:{}", self.user, self.pass).as_bytes())
            );
            let req = Rpc::build_request(&host, port, &auth, &body);
            let mut last = String::new();
            for attempt in 0..4u64 {
                if attempt > 0 {
                    std::thread::sleep(Duration::from_secs(attempt * 2));
                }
                match Self::attempt(&host, port, &req, method) {
                    Ok(v) => return Ok(v),
                    Err(e) if Self::is_transient(&e) => last = e,
                    Err(e) => return Err(e),
                }
            }
            Err(last)
        }

        /// One connect/send/read cycle; pure transport so `call` can retry it.
        fn attempt(host: &str, port: u16, req: &str, method: &str) -> Result<Value, String> {
            let mut stream = TcpStream::connect((host.to_string(), port))
                .map_err(|e| format!("rpc connect {host}:{port}: {e}"))?;
            stream.set_read_timeout(Some(Duration::from_secs(60))).ok();
            stream.set_write_timeout(Some(Duration::from_secs(60))).ok();
            stream
                .write_all(req.as_bytes())
                .map_err(|e| format!("rpc write: {e}"))?;
            let mut buf = Vec::new();
            stream
                .read_to_end(&mut buf)
                .map_err(|e| format!("rpc read: {e}"))?;
            let text = String::from_utf8_lossy(&buf);
            let body_text = text
                .split("\r\n\r\n")
                .nth(1)
                .ok_or_else(|| "rpc: no HTTP body in response".to_string())?;
            let v: Value = serde_json::from_str(body_text).map_err(|e| format!("rpc JSON: {e}"))?;
            if let Some(e) = v.get("error").filter(|e| !e.is_null()) {
                return Err(format!("rpc error for {method}: {e}"));
            }
            Ok(v["result"].clone())
        }

        /// Transport-level failure worth a retry: the node may be momentarily
        /// overloaded or the connection dropped mid-flight. An `rpc JSON`
        /// parse at column 1 means an empty body (the connection dropped
        /// after the headers) — also transient.
        fn is_transient(e: &str) -> bool {
            e.starts_with("rpc connect")
                || e.starts_with("rpc read")
                || e.starts_with("rpc write")
                || e == "rpc: no HTTP body in response"
                || e.contains("rpc JSON: expected value at line 1 column 1")
        }

        pub fn getblockchaininfo(&self) -> Result<(u64, String), String> {
            let v = self.call("getblockchaininfo", json!([]))?;
            Self::parse_chain_info(&v)
        }

        /// Parse a `getblockchaininfo` result into `(height, bestblockhash)`.
        /// Pure — fixture-tested. Core reports the tip under `blocks`
        /// (there is no `height` field in the result object).
        pub fn parse_chain_info(v: &Value) -> Result<(u64, String), String> {
            let height = v["blocks"]
                .as_u64()
                .ok_or_else(|| "getblockchaininfo: no `blocks` field".to_string())?;
            let hash = v["bestblockhash"].as_str().unwrap_or_default().to_string();
            Ok((height, hash))
        }

        pub fn subversion(&self) -> Result<String, String> {
            let v = self.call("getnetworkinfo", json!([]))?;
            Ok(v["subversion"].as_str().unwrap_or("unknown").to_string())
        }

        /// `getblockhash <height>` → the block hash in display (Core RPC) form.
        pub fn getblockhash(&self, height: u64) -> Result<String, String> {
            let v = self.call("getblockhash", json!([height]))?;
            v.as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("getblockhash {height}: non-string result"))
        }
    }
}

// ---------------------------------------------------------------------------
// Step 0 — ElectrumX reachability
// ---------------------------------------------------------------------------

/// Probe each configured ElectrumX server (one connect + `server.version`).
/// Returns the servers that answered; banners are recorded on `state` for
/// provenance.
async fn step0_probe(args: &Args, state: &mut State) -> Vec<(String, u16)> {
    log(&format!(
        "step 0: probing {} ElectrumX server(s)",
        args.electrum.len()
    ));
    let mut up = Vec::new();
    for (host, port) in &args.electrum {
        match ElectrumClient::connect(host, *port).await {
            Ok(mut client) => match client.server_version().await {
                Ok(banner) => {
                    log(&format!("  {host}:{port} UP — {banner}"));
                    up.push((host.clone(), *port));
                    state
                        .electrum_banners
                        .push(format!("{host}:{port} {banner}"));
                }
                Err(e) => log(&format!(
                    "  {host}:{port} TCP up but server.version failed: {e}"
                )),
            },
            Err(e) => log(&format!("  {host}:{port} DOWN — {e}")),
        }
    }
    up
}

// ---------------------------------------------------------------------------
// Source 1 — P2P header walk (A1's stack, persistent connection, resumable)
// ---------------------------------------------------------------------------

/// One `getheaders` round-trip on an already-handshaken transport. Returns
/// the decoded headers (possibly empty — the peer is behind us).
///
/// Mirrors A5-1's proven recipe (`sync/fetch.rs`): single-element cursor
/// locator (display-order hash normalized with `wire_to_display`, which is
/// its own inverse), zero stop, up to [`MAX_HEADERS_RESULTS`] headers per
/// reply; pings and stray traffic are skipped, a `reject` is an error.
async fn getheaders_roundtrip(
    t: &mut Transport,
    cursor: &BlockHash,
    start_height: u64,
    magic: [u8; 4],
) -> Result<Vec<BlockHeader>, String> {
    let req = GetHeaders {
        start_height: start_height as u32,
        // Single-element locator = the cursor (the parent hash of the next
        // header we want — PLAN §4.6; the vectors pin this recipe).
        block_locator: vec![wire_to_display(cursor)],
        hash_stop: wire_to_display(&BlockHash::ZERO),
    };
    let mut enc = Encoder::new();
    req.encode(&mut enc)
        .map_err(|e| format!("encode getheaders: {e}"))?;
    let payload = enc.finish();
    let cmd = Command::new("getheaders").map_err(|e| format!("command: {e}"))?;
    let frame = Frame::new(magic, cmd, payload).map_err(|e| format!("frame: {e}"))?;
    tokio::time::timeout(Duration::from_secs(30), t.write_frame(&frame))
        .await
        .map_err(|_| "write getheaders: timeout".to_string())?
        .map_err(|e| format!("write getheaders: {e}"))?;

    let hdrs_cmd = Command::new("headers").map_err(|e| format!("command: {e}"))?;
    let reject_cmd = Command::new("reject").map_err(|e| format!("command: {e}"))?;
    loop {
        let raw = tokio::time::timeout(Duration::from_secs(30), t.read_frame())
            .await
            .map_err(|_| "read getheaders reply: timeout".to_string())?
            .map_err(|e| format!("read getheaders reply: {e}"))?;
        let f = Frame::decode(&raw).map_err(|e| format!("frame decode: {e}"))?;
        if f.command == hdrs_cmd {
            let p = Payload::decode(&f.command, &f.payload)
                .map_err(|e| format!("headers payload: {e}"))?;
            return match p {
                Payload::Headers(hs) => Ok(hs),
                _ => Err("non-headers payload".to_string()),
            };
        }
        if f.command == reject_cmd {
            return Err("peer sent reject".to_string());
        }
        // Ping / stray traffic: keep reading for the reply.
    }
}

/// One `getdata` round-trip for the genesis block. Core's `getheaders`
/// reply starts *after* the locator match, so a walk anchored at the
/// genesis never sees the genesis header itself — the p2p phase fetches
/// it explicitly so the raw file covers the same 0..=target range as the
/// electrum phase (record 0 = genesis). Mirrors A5-1's `fetch_block`
/// (`sync/fetch.rs`): the first 80 bytes of the `block` reply are the
/// header; pings and stray traffic are skipped, a `reject` is an error.
/// The served header must hash to A2's embedded GENESIS row.
async fn genesis_roundtrip(t: &mut Transport, magic: [u8; 4]) -> Result<BlockHeader, String> {
    // A2's embedded GENESIS hash is display order; the wire carries
    // computation (wire) order — one flip, as in the getheaders locator.
    let invs = vec![Inv {
        inv_type: InvType::Block,
        hash: wire_to_display(&checkpoints::GENESIS.hash),
    }];
    let payload = Payload::GetData(invs)
        .to_vec()
        .map_err(|e| format!("encode getdata: {e}"))?;
    let cmd = Command::new("getdata").map_err(|e| format!("command: {e}"))?;
    let frame = Frame::new(magic, cmd, payload).map_err(|e| format!("frame: {e}"))?;
    tokio::time::timeout(Duration::from_secs(30), t.write_frame(&frame))
        .await
        .map_err(|_| "write getdata: timeout".to_string())?
        .map_err(|e| format!("write getdata: {e}"))?;

    let block_cmd = Command::new("block").map_err(|e| format!("command: {e}"))?;
    let reject_cmd = Command::new("reject").map_err(|e| format!("command: {e}"))?;
    loop {
        let raw = tokio::time::timeout(Duration::from_secs(30), t.read_frame())
            .await
            .map_err(|_| "read block reply: timeout".to_string())?
            .map_err(|e| format!("read block reply: {e}"))?;
        let f = Frame::decode(&raw).map_err(|e| format!("frame decode: {e}"))?;
        if f.command == block_cmd {
            if f.payload.len() < 80 {
                return Err(format!("block reply too short ({} bytes)", f.payload.len()));
            }
            let mut dec = Decoder::new(&f.payload);
            let h = BlockHeader::decode(&mut dec).map_err(|e| format!("header decode: {e}"))?;
            if h.hash() != checkpoints::GENESIS.hash {
                return Err(
                    "getdata genesis: peer served a different block (hash mismatch vs A2 row)"
                        .to_string(),
                );
            }
            return Ok(h);
        }
        if f.command == reject_cmd {
            return Err("peer sent reject".to_string());
        }
        // Ping / stray traffic: keep reading for the reply.
    }
}

/// Walk headers `0..=target` appending 80-byte records to `raw_p2p.bin` —
/// the same range as the electrum phase. Record 0 (the genesis) arrives
/// via `getdata`, since Core's `getheaders` reply starts after the locator
/// match; later records come from the `getheaders` walk. Rotates seeds
/// when a peer is unreachable or behind; backoff respects the BAN
/// mechanics (max one fresh connection per peer per few minutes).
async fn p2p_phase(args: &Args, state: &mut State) -> Result<u64, String> {
    let need = state.target + 1;
    let file = args.dir.join("raw_p2p.bin");
    let mut done = raw_height(&file);
    if done >= need {
        // Fail closed if this file predates the 0-based range: record 0
        // must be the genesis header (an off-by-one walk starts at 1).
        let raw = std::fs::read(&file).map_err(|e| format!("read raw_p2p.bin: {e}"))?;
        let mut dec = Decoder::new(&raw[..80]);
        let first = BlockHeader::decode(&mut dec)
            .map_err(|e| format!("decode first raw_p2p.bin header: {e}"))?;
        if first.hash() != checkpoints::GENESIS.hash {
            return Err(
                "raw_p2p.bin does not start at the genesis (height 0) — it predates the 0-based range; delete it and re-run"
                    .to_string(),
            );
        }
        if done > need {
            // A final peer batch can overshoot the frozen target (the peer
            // picks batch size up to MAX_HEADERS_RESULTS). Truncate to the
            // exact 0..=target range so both sources agree in length for the
            // cross-verify.
            log(&format!(
                "p2p: raw_p2p.bin had {done} headers (batch overshoot) — truncating to {need} (heights 0..=target)"
            ));
            truncate_raw_to(&args.dir, "raw_p2p.bin", need)?;
            done = need;
        } else {
            log(&format!(
                "p2p: raw_p2p.bin already has {done} headers — skipping"
            ));
        }
        return Ok(done);
    }
    let seed_lines: Vec<String> = std::fs::read_to_string(&args.seeds)
        .map_err(|e| format!("cannot read seeds {}: {e}", args.seeds.display()))?
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
        .collect();
    if seed_lines.is_empty() {
        return Err(format!("seed file {} has no entries", args.seeds.display()));
    }
    let magic = Params::MAINNET.magic;
    // A2's embedded GENESIS hash is in display order (its convention).
    let genesis_display = checkpoints::GENESIS.hash;
    let mut cursor = if done == 0 {
        genesis_display
    } else {
        // Cursor = hash of the last fetched header (display order).
        let raw = std::fs::read(&file).map_err(|e| format!("read raw_p2p.bin: {e}"))?;
        let last = &raw[(done - 1) as usize * 80..(done as usize * 80)];
        let mut dec = Decoder::new(last);
        let h = BlockHeader::decode(&mut dec).map_err(|e| format!("decode last header: {e}"))?;
        h.hash()
    };
    let mut start_height = done;
    let target = state.target;
    log(&format!(
        "p2p: walking headers {done}..={target} from {} seed(s) ({})",
        seed_lines.len(),
        seed_lines.join(", ")
    ));
    let mut out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
        .map_err(|e| format!("open raw_p2p.bin: {e}"))?;
    let mut seed_i = 0usize;
    let mut fails = 0usize;
    let mut ever_peers: Vec<String> = Vec::new();
    while done < need {
        let line = seed_lines[seed_i % seed_lines.len()].clone();
        let ep = seed_endpoint(&line)?;
        match connect(&ep, Proxy::None, Duration::from_secs(15)).await {
            Ok(t) => {
                fails = 0;
                let mut hs = Handshake::new(t, HandshakeConfig::new(magic));
                match hs.start(Duration::from_secs(30)).await {
                    Ok(info) => {
                        let mut t = hs.into_inner();
                        if !ever_peers.contains(&ep.to_string()) {
                            ever_peers.push(ep.to_string());
                            state.p2p_peers = ever_peers.clone();
                        }
                        let batch = if done == 0 {
                            // Record 0 must be the genesis, fetched over p2p
                            // (getheaders starts *after* the locator match).
                            match genesis_roundtrip(&mut t, magic).await {
                                Ok(g) => vec![g],
                                Err(e) => {
                                    log(&format!("p2p: {ep} genesis fetch failed: {e}"));
                                    seed_i += 1;
                                    fails += 1;
                                    tokio::time::sleep(backoff(fails)).await;
                                    continue;
                                }
                            }
                        } else {
                            match getheaders_roundtrip(&mut t, &cursor, start_height, magic).await {
                                Ok(b) => b,
                                Err(e) => {
                                    log(&format!("p2p: {ep} round-trip failed: {e}"));
                                    seed_i += 1;
                                    fails += 1;
                                    tokio::time::sleep(backoff(fails)).await;
                                    continue;
                                }
                            }
                        };
                        if batch.is_empty() {
                            log(&format!(
                                "p2p: {ep} (starting_height {:?}) returned nothing at {start_height} — behind; rotating",
                                info.starting_height
                            ));
                            seed_i += 1;
                            tokio::time::sleep(Duration::from_secs(60)).await;
                            continue;
                        }
                        // The peer picks batch size (up to MAX_HEADERS_RESULTS);
                        // a final batch may overshoot the frozen target. Keep
                        // only the prefix the table needs, so both sources
                        // cover exactly 0..=target and the cross-verify's
                        // full-length byte comparison holds.
                        let take = (need.saturating_sub(done)) as usize;
                        let take = take.min(batch.len());
                        let mut bytes = Vec::with_capacity(take * 80);
                        for h in &batch[..take] {
                            let mut enc = Encoder::new();
                            h.encode(&mut enc)
                                .map_err(|e| format!("encode header: {e}"))?;
                            bytes.extend_from_slice(&enc.finish());
                        }
                        if let Err(e) = out.write_all(&bytes) {
                            return Err(format!("write raw_p2p.bin: {e}"));
                        }
                        let _ = out.flush();
                        done += take as u64;
                        start_height += take as u64;
                        let last = batch.get(take - 1).ok_or("empty batch")?;
                        cursor = last.hash();
                        if batch.len() < MAX_HEADERS_RESULTS || done.is_multiple_of(20_000) {
                            log(&format!(
                                "p2p: {done}/{need} headers (batch {take} via {})",
                                ep
                            ));
                        }
                        state.save(&args.dir);
                    }
                    Err(e) => {
                        log(&format!("p2p: {ep} handshake failed: {e}"));
                        seed_i += 1;
                        fails += 1;
                        tokio::time::sleep(backoff(fails)).await;
                    }
                }
            }
            Err(e) => {
                log(&format!("p2p: {ep} connect failed: {e}"));
                seed_i += 1;
                fails += 1;
                if fails.saturating_mul(2) > seed_lines.len() * 4 {
                    return Err(format!(
                        "p2p: too many consecutive failures across {seed_lines:?}"
                    ));
                }
                tokio::time::sleep(backoff(fails)).await;
            }
        }
    }
    log(&format!("p2p: complete ({done} headers)"));
    Ok(done)
}

/// Shrink a raw header file to exactly `need` 80-byte records. A final P2P
/// batch can overshoot the frozen target (the peer picks batch size), and
/// both sources must cover 0..=target exactly for the cross-verify's
/// full-length byte comparison.
fn truncate_raw_to(dir: &Path, name: &str, need: u64) -> Result<(), String> {
    let keep = need * 80;
    // ftruncate requires a writable fd (EINVAL on a read-only fd).
    std::fs::OpenOptions::new()
        .write(true)
        .open(dir.join(name))
        .and_then(|f| f.set_len(keep))
        .map_err(|e| format!("truncate {name} to {keep} bytes: {e}"))?;
    Ok(())
}

/// Backoff under the BAN mechanics: at least a few minutes between fresh
/// connections to the same peer, capped at 15 minutes.
fn backoff(fails: usize) -> Duration {
    let secs = 60u64
        .saturating_mul(u64::try_from(fails).unwrap_or(1))
        .min(900);
    Duration::from_secs(secs)
}

// ---------------------------------------------------------------------------
// Source 2 — ElectrumX header fetch (resumable, server rotation)
// ---------------------------------------------------------------------------

async fn electrum_phase(args: &Args, state: &mut State) -> Result<u64, String> {
    let need = state.target + 1;
    let file = args.dir.join("raw_electrum.bin");
    let mut done = raw_height(&file);
    if done >= need {
        log(&format!(
            "electrum: raw_electrum.bin already has {done} headers — skipping"
        ));
        return Ok(done);
    }
    log(&format!("electrum: fetching headers {done}..={need}"));
    let mut si = 0usize;
    let mut fails = 0usize;
    while done < need {
        let (host, port) = &args.electrum[si % args.electrum.len()];
        match ElectrumClient::connect(host, *port).await {
            Ok(mut client) => {
                fails = 0;
                let from = done;
                let written = Arc::new(AtomicU64::new(0));
                let mut out = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&file)
                    .map_err(|e| format!("open raw_electrum.bin: {e}"))?;
                match client
                    .fetch_headers(from, need, 256, |height, h| {
                        if let Err(e) = out.write_all(h) {
                            return Err(electrumx::ElectrumError::Malformed(format!("write: {e}")));
                        }
                        let w = written.fetch_add(1, Ordering::SeqCst) + 1;
                        if w.is_multiple_of(2_000) {
                            let ts = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or(0);
                            let _ = writeln!(
                                std::io::stdout(),
                                "[{ts}] electrum: {}/{} headers (via {host}:{port})",
                                done + w,
                                need,
                            );
                            let _ = std::io::stdout().flush();
                        }
                        let _ = height;
                        Ok(())
                    })
                    .await
                {
                    Ok(n) => {
                        done += n;
                        log(&format!(
                            "electrum: complete ({done} headers; last server {host}:{port})"
                        ));
                        break;
                    }
                    Err(e) => {
                        let w = written.load(Ordering::SeqCst);
                        done += w;
                        log(&format!(
                            "electrum: {host}:{port} gave up at height {} ({e}); keeping {done} headers, rotating",
                            from + w
                        ));
                        state.save(&args.dir);
                        si += 1;
                        fails += 1;
                        if fails.saturating_mul(2) > args.electrum.len() * 4 {
                            return Err(format!("electrum: all servers exhausted: {e}"));
                        }
                        tokio::time::sleep(Duration::from_secs(60)).await;
                    }
                }
            }
            Err(e) => {
                log(&format!("electrum: {host}:{port} connect failed: {e}"));
                si += 1;
                fails += 1;
                if fails.saturating_mul(2) > args.electrum.len() * 4 {
                    return Err(format!("electrum: all servers unreachable: {e}"));
                }
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
        }
    }
    Ok(done)
}

// ---------------------------------------------------------------------------
// Verification (blocking — after both fetch phases)
// ---------------------------------------------------------------------------

fn verify_chain(args: &Args, state: &mut State) -> Result<Vec<BlockHeader>, String> {
    let raw_p2p = std::fs::read(args.dir.join("raw_p2p.bin"))
        .map_err(|e| format!("read raw_p2p.bin: {e}"))?;
    let raw_el = std::fs::read(args.dir.join("raw_electrum.bin"))
        .map_err(|e| format!("read raw_electrum.bin: {e}"))?;
    let a = gencheck::decode_chain(&raw_p2p).map_err(|e| e.to_string())?;
    let b = gencheck::decode_chain(&raw_el).map_err(|e| e.to_string())?;
    log(&format!("verify: {} headers from each source", a.len()));

    log("verify: two-source byte agreement…");
    let n = gencheck::cross_verify(&a, &b).map_err(|e| e.to_string())?;
    log(&format!("verify: agreement ok over {n} headers"));

    // Both chains stay in wire order through the whole verify phase: the
    // linkage check compares wire bytes on both sides, and `BlockHeader::hash()`
    // re-serializes the header — mutating `prev` before hashing would corrupt
    // every hash from block 1 onward (the off-by-one that broke the 2026-10-30
    // run).
    log("verify: linkage against genesis…");
    gencheck::verify_linkage(&a, checkpoints::GENESIS.hash).map_err(|e| e.to_string())?;
    log("verify: linkage ok");

    log("verify: DGW bad-diffbits over the whole chain…");
    gencheck::verify_dgw(&a, &PowParams::MAINNET).map_err(|e| e.to_string())?;
    log("verify: DGW ok");

    if args.skip_pow {
        log(
            "verify: --skip-pow given — NOT running the full PoW pass (table is invalid without it)",
        );
    } else if state.pow_done < a.len() as u64 {
        let from = state.pow_done as usize;
        let total = a.len();
        let n_records = raw_p2p.len() / 80;
        let count = n_records.min(total);
        log(&format!(
            "verify: full GhostRider PoW pass over headers {from}..{count} ({} threads) — the slow step",
            args.pow_threads
        ));
        let start = std::time::Instant::now();
        let counter = Arc::new(AtomicU64::new(0));
        let failures = Arc::new(Mutex::new(Vec::<(u64, u32)>::new()));
        let counter_t = Arc::clone(&counter);
        let failures_t = Arc::clone(&failures);
        let progress_secs = args.progress_secs;
        let counter_p = Arc::clone(&counter_t);
        let progress = std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(progress_secs));
                let d = counter_p.load(Ordering::Relaxed);
                log(&format!("verify: PoW {d}/{count} headers verified"));
                if d >= count as u64 {
                    break;
                }
            }
        });
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(args.pow_threads)
            .build()
            .map_err(|e| format!("rayon pool: {e}"))?;
        pool.install(move || {
            (from..count).into_par_iter().for_each(|i| {
                let slice = &raw_p2p[i * 80..(i + 1) * 80];
                // len(slice) == 80 by construction (count bounds the index), so
                // copy_from_slice cannot fail.
                let mut bytes = [0u8; 80];
                bytes.copy_from_slice(slice);
                let bits = u32::from_le_bytes([bytes[72], bytes[73], bytes[74], bytes[75]]);
                let h = rl_ghostrider::pow_hash(&bytes);
                // Hash256 is 32 bytes by construction.
                let mut hb = [0u8; 32];
                hb.copy_from_slice(h.as_bytes());
                if !pow_within_target(&hb, bits) {
                    // A poisoned lock only happens if another worker panicked; rayon
                    // propagates that panic regardless, so dropping the record is safe.
                    if let Ok(mut f) = failures_t.lock() {
                        f.push((i as u64, bits));
                    }
                }
                counter_t.fetch_add(1, Ordering::Relaxed);
            });
        });
        drop(progress);
        let fs = match failures.lock() {
            Ok(mut g) => g.drain(..).collect::<Vec<_>>(),
            // Poisoned only if a worker panicked; rayon rethrows that panic first.
            Err(_) => Vec::new(),
        };
        if !fs.is_empty() {
            let sample: Vec<String> = fs
                .iter()
                .take(5)
                .map(|(h, bits)| format!("height {h} (nBits 0x{bits:08x})"))
                .collect();
            return Err(format!(
                "PoW FAILED at {} header(s), e.g. {}",
                fs.len(),
                sample.join(", ")
            ));
        }
        state.pow_done = a.len() as u64;
        state.save(&args.dir);
        log(&format!(
            "verify: PoW pass complete in {:.1} s",
            start.elapsed().as_secs_f64()
        ));
    } else {
        log("verify: PoW pass already done (resumed)");
    }
    state.verified = true;
    state.save(&args.dir);
    Ok(a)
}

// ---------------------------------------------------------------------------
// Table build + getblockhash cross-check + write
// ---------------------------------------------------------------------------

async fn build_and_write(
    args: &Args,
    state: &State,
    chain: &[BlockHeader],
    endpoints: Arc<Vec<(String, u16)>>,
) -> Result<(), String> {
    let raw_p2p = std::fs::read(args.dir.join("raw_p2p.bin"))
        .map_err(|e| format!("read raw_p2p.bin: {e}"))?;

    // Core's §3.15 list drives the off-grid rows (deduped against the grid
    // inside build_table).
    let extra: Vec<u64> = checkpoints::MAINNET.iter().map(|c| c.height).collect();
    let table = gencheck::build_table(chain, SPACING, &extra);
    log(&format!(
        "table: {} rows (grid every {SPACING} + {} Core heights)",
        table.len(),
        extra.len()
    ));
    gencheck::assert_core_list(&table, checkpoints::MAINNET).map_err(|e| e.to_string())?;
    log("table: Core's checkpoint list is a subset of the table ✓");

    let Some(newest_cp) = table.last() else {
        return Err("empty table — nothing to checkpoint".to_string());
    };
    let newest = newest_cp.height;
    let pre = gencheck::pre_headers(&raw_p2p, newest, PRE_HEADERS).map_err(|e| e.to_string())?;
    let rows = gencheck::rows_from_checkpoints(&table);
    log(&format!(
        "table: embedded {} pre-headers (heights {}..={newest})",
        pre.len(),
        newest.saturating_sub(pre.len() as u64)
    ));

    // Independent third check: one getblockhash RPC call per row against the
    // local node (~150 calls — a spot check, not a firehose).
    let rpc = rpc::Rpc::from_cookie(&args.rpc, &args.cookie)?;
    let mut checked = 0u64;
    for row in &table {
        let got = rpc
            .getblockhash(row.height)
            .map_err(|e| format!("getblockhash({}): {e}", row.height))?;
        let want = gencheck::hash_display(&row.hash);
        if got != want {
            return Err(format!(
                "getblockhash mismatch at height {}: rpc {got} != table {want}",
                row.height
            ));
        }
        checked += 1;
        if checked.is_multiple_of(25) {
            log(&format!(
                "table: getblockhash cross-check {checked}/{}",
                table.len()
            ));
        }
    }
    log(&format!(
        "table: getblockhash cross-check passed ({checked} calls)"
    ));

    // Independent ElectrumX root cross-check (06:45 decision): the table's
    // header-Merkle roots follow ElectrumX's `cp_height` convention, so the
    // roots at 5145, 1352257 and the newest checkpoint must equal what
    // ElectrumX itself reports via `blockchain.block.header(H, H)`.
    let mut root_checks = 0u64;
    let check_heights = {
        let mut v: Vec<u64> = vec![5145, 1352257, newest];
        v.dedup();
        v
    };
    let mut si = 0usize;
    let mut fails = 0usize;
    for &h in &check_heights {
        let want = table
            .iter()
            .find(|c| c.height == h)
            .ok_or_else(|| format!("height {h} missing from table (root cross-check)"))?
            .merkle_root;
        loop {
            let (host, port) = &endpoints[si % endpoints.len()];
            match ElectrumClient::connect(host, *port).await {
                Ok(mut c) => match c.block_header_proof(h, h).await {
                    Ok(proof) => {
                        fails = 0;
                        if proof.height != h {
                            return Err(format!(
                                "electrum root check at {h}: server returned height {}",
                                proof.height
                            ));
                        }
                        // ElectrumX's `root` is display-order hex; the table
                        // stores display-order bytes (06:45 decision).
                        let got = gencheck::hash_from_display(&proof.root)
                            .map_err(|e| format!("electrum root check at {h}: bad root: {e}"))?;
                        if got != want {
                            let ex_root = proof.root;
                            return Err(format!(
                                "electrum root mismatch at {h}: electrumx {ex_root} != table {want}"
                            ));
                        }
                        root_checks += 1;
                        log(&format!(
                            "table: electrum root check {h} ✓ ({want}, via {host}:{port})"
                        ));
                        break;
                    }
                    Err(e) => {
                        log(&format!(
                            "table: electrum root check {h} via {host}:{port} failed: {e}; rotating"
                        ));
                        si += 1;
                        fails += 1;
                        if fails.saturating_mul(2) > endpoints.len() * 4 {
                            return Err(format!("electrum root checks exhausted: {e}"));
                        }
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                },
                Err(e) => {
                    log(&format!(
                        "table: electrum {host}:{port} connect failed for root check {h}: {e}; rotating"
                    ));
                    si += 1;
                    fails += 1;
                    if fails.saturating_mul(2) > endpoints.len() * 4 {
                        return Err(format!("electrum root checks unreachable: {e}"));
                    }
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        }
    }
    log(&format!(
        "table: electrum root cross-check passed ({root_checks} heights)"
    ));

    let fetched_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let doc = gencheck::MainnetTable {
        network: "mainnet".into(),
        provenance: gencheck::Provenance {
            p2p_peers: state.p2p_peers.clone(),
            electrum_servers: state.electrum_banners.clone(),
            fetched_at,
            tip_height: state.tip_height,
            tip_hash: state.tip_hash.clone(),
            core_node: state.core_node.clone(),
            getblockhash_checks: checked,
            electrum_root_checks: root_checks,
            spacing: SPACING,
        },
        checkpoints: rows,
        headers: pre.iter().map(|h| hex_of(h)).collect(),
    };
    let out_path = &args.out;
    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {:?}: {e}", parent))?;
    }
    let json = gencheck::to_json(&doc).map_err(|e| e.to_string())?;
    std::fs::write(out_path, &json).map_err(|e| format!("write {}: {e}", out_path.display()))?;
    // Round-trip guard: what we wrote must parse back to the same shape.
    let rt = gencheck::from_json(&json).map_err(|e| e.to_string())?;
    if rt.checkpoints.len() != table.len() || rt.headers.len() != pre.len() {
        return Err("round-trip shape mismatch".to_string());
    }
    log(&format!(
        "wrote {} ({} rows + {} pre-headers, provenance included)",
        out_path.display(),
        table.len(),
        pre.len()
    ));
    Ok(())
}

fn hex_of(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect::<String>()
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let args = match parse_args(&argv) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    if args.help {
        return ExitCode::SUCCESS;
    }
    let started = std::time::Instant::now();
    std::fs::create_dir_all(&args.dir)
        .unwrap_or_else(|e| panic!("mkdir {}: {e}", args.dir.display()));
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("tokio runtime: {e}");
            return ExitCode::FAILURE;
        }
    };

    let code = rt.block_on(async {
        let mut state = State::load(&args.dir).unwrap_or(State {
            target: 0,
            tip_height: 0,
            tip_hash: String::new(),
            core_node: String::new(),
            pow_done: 0,
            verified: false,
            electrum_banners: Vec::new(),
            p2p_peers: Vec::new(),
        });

        // ---- Step 0 (first thing in the run) ----
        let up = step0_probe(&args, &mut state).await;
        if up.is_empty() {
            log("STEP 0 FAILED: all ElectrumX servers are down — no second source available");
            log("card must block `dependency`; do not substitute a source by hand");
            return 2;
        }

        // ---- Freeze the tip ----
        if state.target == 0 {
            let rpc = match rpc::Rpc::from_cookie(&args.rpc, &args.cookie) {
                Ok(r) => r,
                Err(e) => {
                    log(&format!("cannot reach local Core RPC: {e}"));
                    return 1;
                }
            };
            let (tip_h, tip_hash) = match rpc.getblockchaininfo() {
                Ok(v) => v,
                Err(e) => {
                    log(&format!("getblockchaininfo failed: {e}"));
                    return 1;
                }
            };
            let sub = rpc.subversion().unwrap_or_else(|e| format!("unknown ({e})"));
            state.tip_height = tip_h;
            state.tip_hash = tip_hash.clone();
            state.core_node = sub.clone();
            state.target = gencheck::newest_grid_height(tip_h, SPACING);
            state.save(&args.dir);
            log(&format!(
                "tip frozen: height {tip_h} ({tip_hash}) via {sub}; fetch target (newest {SPACING} grid) = {}",
                state.target
            ));
        } else {
            log(&format!(
                "resuming: target {} (tip was {})",
                state.target, state.tip_height
            ));
        }

        // ---- Fetch from both sources ----
        if let Err(e) = p2p_phase(&args, &mut state).await {
            log(&format!("p2p phase failed: {e}"));
            return 1;
        }
        if let Err(e) = electrum_phase(&args, &mut state).await {
            log(&format!("electrum phase failed: {e}"));
            return 1;
        }

        // ---- Verify (slow PoW pass included) ----
        let chain = match verify_chain(&args, &mut state) {
            Ok(c) => c,
            Err(e) => {
                log(&format!("verification failed: {e}"));
                return if e.contains("PoW FAILED") { 3 } else { 1 };
            }
        };

        // ---- Table + cross-check + write ----
        // Reconnect to the step-0 survivors for the live ElectrumX root
        // cross-check (the fetch phases already rotated their own clients).
        let endpoints = Arc::new(up.clone());
        match build_and_write(&args, &state, &chain, endpoints).await {
            Ok(()) => 0,
            Err(e) => {
                log(&format!("table phase failed: {e}"));
                1
            }
        }
    });

    let secs = started.elapsed().as_secs();
    if code == 0 {
        log(&format!(
            "done: {} — total wall {:.1} min (PoW pass dominates; see log)",
            args.out.display(),
            secs as f64 / 60.0
        ));
    }
    ExitCode::from(code)
}

#[cfg(test)]
mod tests {
    use super::rpc::{Rpc, b64};
    use serde_json::{Value, json};

    #[test]
    fn rpc_b64_matches_known_vectors() {
        assert_eq!(b64(b""), "");
        assert_eq!(b64(b"a"), "YQ==");
        assert_eq!(b64(b"ab"), "YWI=");
        assert_eq!(b64(b"abc"), "YWJj");
        assert_eq!(b64(b"abcde"), "YWJjZGU=");
        assert_eq!(b64(b"user:pass"), "dXNlcjpwYXNz");
    }

    #[test]
    fn rpc_request_is_exactly_the_http_bytes() {
        // Byte-exact guard: a stray line-continuation in the request literal
        // once made the node answer 400 (empty body -> JSON parse failure).
        let body = "{\"jsonrpc\":\"1.0\"}";
        let req = Rpc::build_request("127.0.0.1", 18776, "Basic Zm9v", body);
        let want = "POST / HTTP/1.1\r\nHost: 127.0.0.1:18776\r\nAuthorization: Basic Zm9v\r\nContent-Type: application/json\r\nContent-Length: 17\r\nConnection: close\r\n\r\n{\"jsonrpc\":\"1.0\"}";
        assert_eq!(req, want);
    }

    #[test]
    fn chain_info_fixture_uses_core_field_names() {
        // Fixture trimmed from a live mainnet-node `getblockchaininfo` result:
        // the tip height lives under `blocks`, not `height`.
        let v: Value = serde_json::from_str(
            r#"{"chain":"main","blocks":1461837,"headers":1461837,"bestblockhash":"d559d3db75ae51768e62f6dc8a27cbc53e40fca03a49da6349aa34057b1b875d","difficulty":0.1551609023410865,"initialblockdownload":false}"#,
        )
        .unwrap();
        assert_eq!(
            Rpc::parse_chain_info(&v),
            Ok((
                1_461_837,
                "d559d3db75ae51768e62f6dc8a27cbc53e40fca03a49da6349aa34057b1b875d".to_string()
            ))
        );
        // No `blocks` → typed error, not a silent default.
        assert!(Rpc::parse_chain_info(&json!({"chain":"main"})).is_err());
    }

    #[test]
    fn truncate_raw_to_shrinks_overshot_file() {
        // A final P2P batch can overshoot the frozen target; the self-heal
        // on resume must land the file at exactly `need` 80-byte records.
        let dir = std::env::temp_dir().join(format!(
            "rl-gc-trunc-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("raw_p2p.bin");
        std::fs::write(&path, vec![0u8; 134 * 80]).unwrap(); // batch overshot by 7
        super::truncate_raw_to(&dir, "raw_p2p.bin", 127).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 127 * 80);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn getdata_genesis_request_wire_bytes() {
        // Pinned bytes of the p2p phase's record-0 fetch: one inv, type 2
        // (Block), hash in wire (computation) order — the reversal of A2's
        // display-order H_GENESIS, matching block 0's wire hash as served
        // by the live mainnet node (verified entry-by-entry in the gen run).
        let invs = vec![super::Inv {
            inv_type: super::InvType::Block,
            hash: super::wire_to_display(&super::checkpoints::GENESIS.hash),
        }];
        let bytes = super::Payload::GetData(invs).to_vec().unwrap();
        assert_eq!(bytes.len(), 1 + 4 + 32, "count | inv type | hash");
        assert_eq!(bytes[0], 1, "one inv");
        assert_eq!(&bytes[1..5], &2u32.to_le_bytes(), "InvType::Block = 2");
        const WIRE_GENESIS: [u8; 32] = [
            0xa0, 0xee, 0xca, 0x41, 0x6f, 0x68, 0x53, 0x30, 0xd9, 0x3d, 0xda, 0x38, 0xdc, 0x86,
            0xf5, 0xd3, 0xa9, 0xbf, 0xff, 0x55, 0xc6, 0x8f, 0xda, 0x7a, 0x56, 0xb9, 0x78, 0x72,
            0xf0, 0x5d, 0x9e, 0xb7,
        ];
        assert_eq!(
            &bytes[5..],
            WIRE_GENESIS.as_slice(),
            "inv hash = wire genesis"
        );
    }
}
