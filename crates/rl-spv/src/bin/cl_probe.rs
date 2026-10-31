//! `cl_probe` — best-ChainLock probe (P3-A2-2, PLAN §5.2 step 6).
//!
//! Connects to seeded P2P peers, asks for the best ChainLock (`mempool` →
//! `inv` → `getdata` → `clsig`), fetches the target block headers from a
//! read-only JSON-RPC oracle, reconstructs the guard header chain, and
//! verifies the signature against the historical quorum pool at h−8
//! (A2-1's [`ChainLockGuard::check`], with an SML jump diff over the same
//! peers).
//!
//! Output: one JSON line on stdout,
//!
//! ```text
//! {"height":H,"block_hash":"<display hex>","verified":true|false,
//!  "live":true|false,"tip":T}
//! ```
//!
//! Exit code 0 iff `verified` is true; 1 otherwise. Diagnostics go to
//! stderr. The oracle is used read-only (`getblockcount`, `getbestchainlock`,
//! `getblockhash`, `getblock <hash> 0`) — never stop or restart it.
//!
//! Usage:
//! ```text
//! cl_probe --chain mainnet|regtest --seeds FILE [--target HEIGHT]
//!          [--oracle HOST:PORT] [--cookie-file PATH | --rpc USER:PASS]
//!          --dir PATH
//! ```
//!
//! `--seeds` is one `host:port` per line (mainnet: port 10226 only).
//! `--dir` is a fresh directory for the cold store (the probe never reuses
//! another run's data).

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use rl_p2p::peer::transport::{Endpoint, Proxy};
use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{Decodable, Decoder};
use rl_primitives::network::{Chain, Params};
use serde_json::Value;
use tokio::net::TcpStream;

use rl_spv::chain::HeaderChain;
use rl_spv::chainlock::{ChainLockGuard, fetch_best_clsig};
use rl_spv::params::{MAINNET, REGTEST};
use rl_spv::sml::{SliceHeaders, TcpMnListFetcher};
use rl_spv::store::Store;

const SIGN_OFFSET: u64 = 8; // Core's CL sign-height offset (spec 09 §3.9)

struct Args {
    chain: Chain,
    seeds: PathBuf,
    dir: PathBuf,
    oracle: String,
    cookie_file: Option<PathBuf>,
    rpc_auth: Option<String>,
    target: Option<u64>,
}

fn main() -> ExitCode {
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("cl_probe: build runtime: {e}");
            return ExitCode::from(1);
        }
    };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rt.block_on(async_main()))) {
        Ok(code) => code,
        Err(_) => {
            eprintln!("cl_probe: panic");
            ExitCode::from(1)
        }
    }
}

async fn async_main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("cl_probe: {e}");
            return ExitCode::from(1);
        }
    };
    let params = Params::for_chain(args.chain);
    let net = if args.chain == Chain::Mainnet {
        &MAINNET
    } else {
        &REGTEST
    };

    // 1. Oracle: tip + target height + the h−8..h headers (raw, verbosity 1).
    let rpc = match Rpc::connect(
        &args.oracle,
        args.rpc_auth.clone(),
        args.cookie_file.clone(),
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cl_probe: oracle {}: {e}", args.oracle);
            return ExitCode::from(1);
        }
    };
    let tip: u64 = match rpc.call("getblockcount", &serde_json::json!([])).await {
        Ok(v) => v.as_u64().unwrap_or(0),
        Err(e) => {
            eprintln!("cl_probe: getblockcount: {e}");
            return ExitCode::from(1);
        }
    };
    let target = match args.target {
        Some(t) => t,
        None => match rpc.call("getbestchainlock", &serde_json::json!([])).await {
            Ok(v) => match v.get("height").and_then(Value::as_u64) {
                Some(h) => h,
                None => {
                    eprintln!("cl_probe: no best chainlock reported by the oracle");
                    return ExitCode::from(1);
                }
            },
            Err(e) => {
                eprintln!("cl_probe: getbestchainlock: {e}");
                return ExitCode::from(1);
            }
        },
    };
    let lo = target.saturating_sub(SIGN_OFFSET);
    let mut headers: Vec<(u64, BlockHeader)> = Vec::with_capacity(SIGN_OFFSET as usize + 1);
    for h in lo..=target {
        let hash = match rpc
            .hex_result("getblockhash", &serde_json::json!([h]))
            .await
        {
            Ok(x) => x,
            Err(e) => {
                eprintln!("cl_probe: getblockhash {h}: {e}");
                return ExitCode::from(1);
            }
        };
        let raw = match rpc
            .hex_result("getblock", &serde_json::json!([hash, 0]))
            .await
        {
            Ok(x) => x,
            Err(e) => {
                eprintln!("cl_probe: getblock {hash}: {e}");
                return ExitCode::from(1);
            }
        };
        let bytes = match hex_decode(&raw) {
            Some(b) if b.len() >= 80 => b,
            _ => {
                eprintln!("cl_probe: getblock {hash} returned a non-header payload");
                return ExitCode::from(1);
            }
        };
        let header = match BlockHeader::decode(&mut Decoder::new(&bytes[..80])) {
            Ok(hdr) if hdr.hash().to_display_hex() == hash => hdr,
            Ok(_) => {
                eprintln!("cl_probe: header at {h} does not hash to {hash}");
                return ExitCode::from(1);
            }
            Err(e) => {
                eprintln!("cl_probe: decode header at {h}: {e}");
                return ExitCode::from(1);
            }
        };
        eprintln!("cl_probe: header {h} {hash}");
        headers.push((h, header));
    }

    // 2. Guard chain: h−8..h contiguous (tip = target). The guard pins the
    //    clsig hash through this chain; header lookups for `check` come
    //    straight from the window via `SliceHeaders` (step 6).
    let build_chain = |hs: &[(u64, BlockHeader)]| {
        let mut chain = HeaderChain::new();
        for (_, h) in hs {
            chain.connect(h).map_err(|e| e.to_string())?;
        }
        Ok::<_, String>(chain)
    };
    let guard_chain = match build_chain(&headers) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cl_probe: build guard chain: {e}");
            return ExitCode::from(1);
        }
    };

    // 3. Cold store + guard (TCP SML fetcher for this network's magic).
    let store = match Store::open_cold(&args.dir, 0) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("cl_probe: open store {}: {e}", args.dir.display());
            return ExitCode::from(1);
        }
    };
    let mut guard =
        match ChainLockGuard::<TcpMnListFetcher>::new(net, params.magic, store, guard_chain) {
            Ok(g) => g,
            Err(e) => {
                eprintln!("cl_probe: build guard: {e}");
                return ExitCode::from(1);
            }
        };

    // 4. Seeded endpoints (mainnet: port 10226 only — network rule).
    let raw_seeds = match std::fs::read_to_string(&args.seeds) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("cl_probe: read seeds {}: {e}", args.seeds.display());
            return ExitCode::from(1);
        }
    };
    let mut endpoints = Vec::new();
    for line in raw_seeds.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let ep = match Endpoint::parse(line) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("cl_probe: bad seed `{line}`: {e}");
                return ExitCode::from(1);
            }
        };
        if args.chain == Chain::Mainnet && ep.port != 10226 {
            eprintln!("cl_probe: skipping {ep}: mainnet peers are port 10226 only");
            continue;
        }
        endpoints.push(ep);
    }
    if endpoints.is_empty() {
        eprintln!("cl_probe: no usable seeds");
        return ExitCode::from(1);
    }
    eprintln!(
        "cl_probe: {} seed endpoint(s), tip {tip}, target {target}",
        endpoints.len()
    );

    // 5. Best ChainLock over the peers.
    let clsig = match fetch_best_clsig(
        &params,
        &endpoints,
        Proxy::None,
        Duration::from_secs(10),
        Duration::from_secs(120),
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cl_probe: {e}");
            return ExitCode::from(1);
        }
    };
    eprintln!(
        "cl_probe: clsig height {} hash {} (oracle target {})",
        clsig.height,
        clsig.block_hash.to_display_hex(),
        target
    );

    // 6. Verify against the §3.9 quorum pool at h−8 (SML jump diff). The
    //    window headers serve as the header source directly (`SliceHeaders`)
    //    — an unanchored HeaderChain cannot index by height (all nodes
    //    resolve height=None without an anchor), but the guard pins the
    //    clsig hash through its own chain regardless.
    let src = SliceHeaders::new(&headers);
    let verified = match guard.check(&clsig, &src, &endpoints).await {
        Ok(a) => {
            eprintln!("cl_probe: accepted (event {:?})", a.event);
            true
        }
        Err(e) => {
            eprintln!("cl_probe: verification failed: {e}");
            false
        }
    };
    let live = verified && guard.is_live(tip);
    if verified {
        let st = guard.live_status(tip);
        eprintln!("cl_probe: live status: {st:?} (tip {tip})");
    }

    println!(
        "{}",
        serde_json::json!({
            "height": clsig.height,
            "block_hash": clsig.block_hash.to_display_hex(),
            "verified": verified,
            "live": live,
            "tip": tip,
        })
    );
    if verified {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

/// Read-only JSON-RPC client (basic auth from `--rpc USER:PASS` or a cookie
/// file `user:pass`). Opens a fresh TCP connection per call: the request
/// advertises `Connection: close`, so the server drops the socket after
/// each response.
struct Rpc {
    hostport: String,
    auth: String,
}

impl Rpc {
    async fn connect(
        hostport: &str,
        rpc_auth: Option<String>,
        cookie_file: Option<PathBuf>,
    ) -> Result<Self, String> {
        let auth = match rpc_auth {
            Some(a) => a,
            None => {
                let path = cookie_file.ok_or("no --rpc USER:PASS and no --cookie-file")?;
                let content = std::fs::read_to_string(&path)
                    .map_err(|e| format!("read {}: {e}", path.display()))?;
                content.trim().to_string()
            }
        };
        auth.split_once(':')
            .ok_or("--rpc/--cookie must be USER:PASS")?;
        let b64 = base64_userpass(&auth);
        Ok(Self {
            hostport: hostport.to_string(),
            auth: format!("Basic {b64}"),
        })
    }

    /// Call and return the full JSON result (object/array).
    async fn call(&self, method: &str, params: &Value) -> Result<Value, String> {
        let body = serde_json::json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        let raw = self.post(&body.to_string()).await?;
        let v: Value = serde_json::from_str(&raw).map_err(|e| format!("parse {method}: {e}"))?;
        if let Some(err) = v.get("error")
            && !err.is_null()
        {
            return Err(format!("{method}: {err}"));
        }
        Ok(v.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Call and return a string result (hex or text).
    async fn hex_result(&self, method: &str, params: &Value) -> Result<String, String> {
        let v = self.call(method, params).await?;
        v.as_str()
            .map(|s| s.to_string())
            .ok_or_else(|| format!("{method}: non-string result"))
    }

    async fn post(&self, body: &str) -> Result<String, String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = TcpStream::connect(&self.hostport)
            .await
            .map_err(|e| format!("connect {}: {e}", self.hostport))?;
        let req = format!(
            "POST / HTTP/1.1\r\nHost: localhost\r\nAuthorization: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            self.auth,
            body.len(),
            body
        );
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| format!("write: {e}"))?;
        let mut buf = Vec::new();
        stream
            .read_to_end(&mut buf)
            .await
            .map_err(|e| format!("read: {e}"))?;
        let text = String::from_utf8_lossy(&buf).into_owned();
        // Split headers/body at the first blank line.
        match text.find("\r\n\r\n") {
            Some(i) => Ok(text[i + 4..].to_string()),
            None => Err(String::from("malformed HTTP response")),
        }
    }
}

/// base64(USER:PASS) — 4-char alphabet, standard padding (RFC 4648).
fn base64_userpass(userpass: &str) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let input = userpass.as_bytes();
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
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
    let mut out = Vec::with_capacity(s.len() / 2);
    for pair in s.as_bytes().chunks(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

fn parse_args(it: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut chain = Chain::Mainnet;
    let mut seeds: Option<PathBuf> = None;
    let mut dir: Option<PathBuf> = None;
    let mut oracle = "127.0.0.1:18776".to_string();
    let mut cookie_file: Option<PathBuf> = None;
    let mut rpc_auth: Option<String> = None;
    let mut target: Option<u64> = None;
    let mut it = it.into_iter().peekable();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--chain" => {
                let v = it.next().ok_or("--chain needs a value")?;
                chain = match v.as_str() {
                    "mainnet" => Chain::Mainnet,
                    "regtest" => Chain::Regtest,
                    other => return Err(format!("unknown chain `{other}`")),
                };
            }
            "--seeds" => seeds = Some(PathBuf::from(it.next().ok_or("--seeds needs a value")?)),
            "--dir" => dir = Some(PathBuf::from(it.next().ok_or("--dir needs a value")?)),
            "--oracle" => oracle = it.next().ok_or("--oracle needs a value")?,
            "--cookie-file" => {
                cookie_file = Some(PathBuf::from(
                    it.next().ok_or("--cookie-file needs a value")?,
                ))
            }
            "--rpc" => rpc_auth = Some(it.next().ok_or("--rpc needs USER:PASS")?),
            "--target" => {
                target = Some(
                    it.next()
                        .ok_or("--target needs a value")?
                        .parse()
                        .map_err(|e| format!("bad --target: {e}"))?,
                )
            }
            other => return Err(format!("unknown arg `{other}`")),
        }
    }
    Ok(Args {
        chain,
        seeds: seeds.ok_or("--seeds is required")?,
        dir: dir.ok_or("--dir is required")?,
        oracle,
        cookie_file,
        rpc_auth,
        target,
    })
}
