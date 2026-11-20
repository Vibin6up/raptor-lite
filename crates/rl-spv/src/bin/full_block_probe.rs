//! `full_block_probe` — mainnet cost of the F6 full-block catch-up window
//! (P4-B1-F6E decision 2).
//!
//! Measures what the short catch-up costs on mainnet: fetch the last N
//! blocks (default 720 = `CATCHUP_FULL_BLOCKS`) over READ-ONLY P2P from
//! the embedded seeds — no wallet, no RPC — exactly the way the SPV
//! runtime fetches them (`TcpSegmentFetcher::fetch_full_block`: a fresh
//! connect + version handshake per block), verify each against the
//! merkle root of the matching `getheaders` header with
//! `rl_primitives::block::verify_full_block`, and print the count, total
//! bytes, seconds and the largest block.
//!
//! The `getheaders` segment starts at the newest checkpoint (the table
//! the wallet cold-starts from, `checkpoints_mainnet.json`) and runs to
//! the peer's tip; only its tail (`--count`) becomes full blocks.
//!
//! Usage: `full_block_probe [--count N] [--seeds PATH]`

use std::time::{Duration, Instant};

use rl_p2p::peer::transport::Endpoint;
use rl_primitives::block::{BlockHash, verify_full_block};
use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::hash::Hash256;
use rl_spv::sync::{SegmentFetcher, TcpSegmentFetcher};

/// Mainnet P2P port (network rule: 10226 only).
const MAINNET_P2P_PORT: u16 = 10226;
/// `crates/rl-p2p/seeds/mainnet.json` (spec 01) — the same embedded seed
/// list the wallet uses when no endpoint is supplied.
const EMBEDDED_SEEDS: &str = include_str!("../../../rl-p2p/seeds/mainnet.json");
/// `crates/rl-spv/checkpoints_mainnet.json` (P2-A5-2's committed table):
/// the cold-start checkpoint table; its newest row anchors `getheaders`.
const TABLE_JSON: &str = include_str!("../../checkpoints_mainnet.json");
/// Safety cap for the bootstrap header segment (the peer stops at its
/// tip well before this, like `scan_probe`).
const MAX_SEGMENT_HEADERS: usize = 2_000_000;
/// Default window — `CATCHUP_FULL_BLOCKS` in `crates/rl-core/src/spv.rs`.
const DEFAULT_COUNT: usize = 720;

const USAGE: &str = "usage: full_block_probe [--count N] [--batch N] [--seeds PATH]";

struct Args {
    count: usize,
    /// P4-B1-F8: full blocks per connection (one `getdata`). 1 is the
    /// old one-connection-per-block behaviour; 16 is `FULL_BLOCK_BATCH`.
    batch: usize,
    seeds_path: Option<String>,
}

fn parse_args() -> Result<Args, String> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut count = DEFAULT_COUNT;
    let mut batch = 1usize;
    let mut seeds_path: Option<String> = None;
    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            "--count" => {
                i += 1;
                count = argv
                    .get(i)
                    .ok_or("missing value for --count")?
                    .parse()
                    .map_err(|e| format!("--count: {e}"))?;
                if count == 0 {
                    return Err("--count must be > 0".into());
                }
            }
            "--batch" => {
                i += 1;
                batch = argv
                    .get(i)
                    .ok_or("missing value for --batch")?
                    .parse()
                    .map_err(|e| format!("--batch: {e}"))?;
                if batch == 0 {
                    return Err("--batch must be > 0".into());
                }
            }
            "--seeds" => {
                i += 1;
                seeds_path = Some(argv.get(i).ok_or("missing value for --seeds")?.clone());
            }
            other => return Err(format!("unknown argument {other:?} — {USAGE}")),
        }
        i += 1;
    }
    Ok(Args {
        count,
        batch,
        seeds_path,
    })
}

/// Parse a seed file (`{"port": N, "seeds": [{"host", "port"}…]}`) into
/// endpoints — the same shape `bin/scan_probe.rs` loads.
fn load_seeds(raw: &str) -> Result<Vec<Endpoint>, String> {
    let v: serde_json::Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    let default_port = v
        .get("port")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(MAINNET_P2P_PORT as u64) as u16;
    let seeds = v
        .get("seeds")
        .and_then(serde_json::Value::as_array)
        .ok_or("seeds file missing `seeds` array")?;
    let mut out = Vec::new();
    for s in seeds {
        let Some(host) = s.get("host").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let port = s
            .get("port")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(default_port as u64) as u16;
        out.push(Endpoint::new(host, port));
    }
    if out.is_empty() {
        return Err("seeds file resolved no endpoints".into());
    }
    Ok(out)
}

/// Operational failure — printed by `main` (a non-zero exit status),
/// like the other probe binaries.
#[derive(Debug)]
struct ProbeError(String);

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ProbeError {}

#[tokio::main]
async fn main() -> Result<(), ProbeError> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.iter().any(|a| matches!(a.as_str(), "--help" | "-h")) {
        println!("{USAGE}");
        return Ok(());
    }
    let args = parse_args().map_err(|e| ProbeError(format!("full_block_probe: {e}")))?;
    // The seed list: the embedded file by default, or `--seeds PATH` to
    // override (same shape).
    let seeds_raw: std::borrow::Cow<'_, str> = match args.seeds_path {
        Some(ref p) => match std::fs::read_to_string(p) {
            Ok(t) => std::borrow::Cow::Owned(t),
            Err(e) => return Err(ProbeError(format!("full_block_probe: seeds file {p}: {e}"))),
        },
        None => std::borrow::Cow::Borrowed(EMBEDDED_SEEDS),
    };
    let seeds =
        load_seeds(&seeds_raw).map_err(|e| ProbeError(format!("full_block_probe: seeds: {e}")))?;
    run(&args, &seeds)
        .await
        .map_err(|e| ProbeError(format!("full_block_probe: {e}")))
}

async fn run(args: &Args, seeds: &[Endpoint]) -> Result<(), String> {
    // The cold-start anchor: the newest checkpoint of the table the
    // wallet itself starts from (a stored, LOCK.sha256-pinned header).
    let table = rl_spv::gen_checkpoints::from_json(TABLE_JSON)
        .map_err(|e| format!("checkpoint table: {e}"))?;
    let cp = table
        .checkpoints
        .last()
        .ok_or("checkpoint table has no rows")?;
    let anchor =
        Hash256::from_display_hex(&cp.hash).map_err(|e| format!("checkpoint hash: {e}"))?;
    eprintln!(
        "[probe] anchor: checkpoint height {} ({}); window {} block(s); {} seed(s)",
        cp.height,
        cp.hash,
        args.count,
        seeds.len()
    );

    let params = rl_primitives::network::Params::MAINNET;
    let fetcher = TcpSegmentFetcher::new(params.magic).with_read_timeout(Duration::from_secs(60));

    // ---- Phase 1: the bootstrap header segment (checkpoint → tip) ------
    let mut segment: Option<Vec<rl_primitives::block::BlockHeader>> = None;
    let mut ep_used: Option<&Endpoint> = None;
    for ep in seeds {
        let res = fetcher
            .fetch_headers(
                ep,
                anchor,
                cp.height + 1,
                MAX_SEGMENT_HEADERS,
                BlockHash::ZERO,
            )
            .await;
        match res {
            Ok(hs) if !hs.is_empty() => {
                segment = Some(hs);
                ep_used = Some(ep);
                break;
            }
            Ok(_) => eprintln!(
                "[probe] {} announced an empty segment; next seed",
                ep_str(ep)
            ),
            Err(e) => eprintln!("[probe] {} failed ({e}); next seed", ep_str(ep)),
        }
    }
    let (headers, ep_used) = match (segment, ep_used) {
        (Some(h), Some(ep)) => (h, ep),
        _ => return Err("no seed returned the bootstrap header segment".into()),
    };
    if headers.len() < args.count {
        return Err(format!(
            "segment shorter than the window: {} header(s) from checkpoint {} to tip; need {}",
            headers.len(),
            cp.height,
            args.count
        ));
    }
    // The peer's announced tip (for the report; the segment runs to its
    // active chain's tip).
    let tip = fetcher
        .probe_tip(ep_used)
        .await
        .map_err(|e| format!("probe_tip: {e}"))?
        .unwrap_or_else(|| cp.height + headers.len() as u64);

    // ---- Phase 2: the window's tail, full blocks ------------------------
    let first = headers.len() - args.count;
    let tail = &headers[first..];
    let lo = cp.height + 1 + first as u64;
    let hi = cp.height + headers.len() as u64;
    // Linkage sanity: consecutive tail headers must chain (guards the
    // height arithmetic below).
    for pair in tail.windows(2) {
        if pair[1].prev_block != pair[0].hash() {
            return Err(format!(
                "header linkage broken between {} and {}",
                pair[0].hash().to_display_hex(),
                pair[1].hash().to_display_hex()
            ));
        }
    }
    eprintln!(
        "[probe] fetching {n} full blocks, heights {lo}..{hi}, batch {batch} per connection, from {peer}",
        n = args.count,
        batch = args.batch,
        peer = ep_str(ep_used)
    );

    let t0 = Instant::now();
    let mut verified = 0u64;
    let mut total_bytes = 0u64;
    let mut largest = (0u64, 0u64); // (bytes, height)
    let mut per_peer_blocks: std::collections::HashMap<String, u64> =
        std::collections::HashMap::new();
    let batch = args.batch.max(1);
    let mut start = 0usize;
    while start < tail.len() {
        let end = (start + batch).min(tail.len());
        let chunk = &tail[start..end];
        // P4-B1-F8: ONE connection per batch — one `getdata` for every
        // hash of the chunk, replies matched by header hash. A hash the
        // seed did not serve (fetch failure, notfound, or a verification
        // failure) is retried on the next seed before being fatal.
        let mut results: Vec<Option<(String, rl_primitives::block::Block)>> =
            (0..chunk.len()).map(|_| None).collect();
        let mut last_errs: Vec<Option<String>> = (0..chunk.len()).map(|_| None).collect();
        for k in 0..seeds.len() {
            let still: Vec<usize> = (0..chunk.len()).filter(|&j| results[j].is_none()).collect();
            if still.is_empty() {
                break;
            }
            let ep = &seeds[(start + k) % seeds.len()];
            let hashes: Vec<BlockHash> = still.iter().map(|&j| chunk[j].hash()).collect();
            for (pos, res) in fetcher
                .fetch_full_blocks(std::slice::from_ref(ep), &hashes, None)
                .await
                .into_iter()
                .enumerate()
            {
                let j = still[pos];
                match res {
                    Ok(block) => match verify_full_block(&block, chunk[j].merkle_root) {
                        Ok(()) => {
                            results[j] = Some((ep_str(ep), block));
                        }
                        // The getheaders path is independent of the
                        // getdata reply: another seed may serve the true
                        // block — keep retrying.
                        Err(e) => last_errs[j] = Some(format!("{ep}: verify: {e}")),
                    },
                    Err(e) => last_errs[j] = Some(format!("{ep}: fetch: {e}")),
                }
            }
        }
        for (j, result) in results.iter().enumerate() {
            let height = lo + (start + j) as u64;
            let Some((peer, block)) = result else {
                return Err(format!(
                    "block at height {height} ({}): every seed failed: {}",
                    chunk[j].hash().to_display_hex(),
                    last_errs[j].clone().unwrap_or_else(|| "unknown".into())
                ));
            };
            let mut enc = Encoder::new();
            block
                .encode(&mut enc)
                .map_err(|e| format!("re-encode height {height}: {e}"))?;
            let n = enc.finish().len() as u64;
            total_bytes += n;
            if n > largest.0 {
                largest = (n, height);
            }
            verified += 1;
            *per_peer_blocks.entry(peer.clone()).or_insert(0) += 1;
        }
        start = end;
    }
    let secs = t0.elapsed().as_secs_f64();
    let wire = fetcher.bytes_fetched();

    // ---- Report ---------------------------------------------------------
    println!(
        "full_block_probe: {verified} mainnet block(s), heights {lo}..={hi} (peer tip {tip}, batch {b})",
        b = args.batch
    );
    println!(
        "  total_block_bytes: {total_bytes} ({mb:.1} MiB)",
        mb = total_bytes as f64 / (1024.0 * 1024.0)
    );
    println!(
        "  largest_block: {} bytes @ height {}",
        largest.0, largest.1
    );
    println!(
        "  wire_bytes (sent+received frames, incl. {h} bootstrap headers): {wire} ({mb:.1} MiB)",
        h = headers.len(),
        mb = wire as f64 / (1024.0 * 1024.0)
    );
    println!("  seconds: {secs:.1}");
    let mut per_peer: Vec<(String, u64)> = per_peer_blocks.into_iter().collect();
    per_peer.sort();
    for (peer, n) in per_peer {
        println!("  {peer}: {n} block(s)");
    }
    Ok(())
}

fn ep_str(ep: &Endpoint) -> String {
    format!("{}:{}", ep.host, ep.port)
}
