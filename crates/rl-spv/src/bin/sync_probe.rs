#![forbid(unsafe_code)]
//! `sync_probe` — run the rl-spv sync driver against a seed list and report
//! the outcome as JSON (the sync half of `mainnet-ro`; PLAN §5.2 step 3).
//! A5-3 wraps this bin, so the output shape below is a **frozen contract** —
//! change it only with a card that re-runs A5-3.
//!
//! # What it does
//!
//! 1. Loads the seed file and opens (or creates) the header store in
//!    `--dir` (`chain.sqlite` + `headers.dat`).
//! 2. Handshakes every seed concurrently (A1 transport) and records the
//!    announced starting heights.
//! 3. Hands the peers + tips to the sync driver: cold start from the
//!    resolved checkpoint, segmented download (≤ 2000 headers per
//!    `getheaders` reply), GhostRider PoW policy (A4), then tip agreement
//!    (§5.13). Bans from the run are applied to the `PeerManager`, which
//!    persists its address book through the sqlite `AddressStore`
//!    (`peers` table) — good peers, scores and bans survive restarts.
//! 4. Repeats (fresh handshakes each pass) until the run is synced or the
//!    deadline expires.
//!
//! # Seed file format (`--seeds path`)
//!
//! One peer per line, `host[:port]` (IPv4/IPv6 literal or hostname); a line
//! without a port uses the chain's default P2P port (`Params::ports.p2p`:
//! 10226 mainnet, 19899 regtest). Blank lines and `#` comments ignored.
//!
//! # Output (stdout, one JSON object)
//!
//! ```json
//! {
//!   "tip": 612345,
//!   "synced": true,
//!   "tip_peers": 4,
//!   "sixteen_groups": 3,
//!   "time_ms": 42100,
//!   "bytes": 49000000,
//!   "phase_events": 4,
//!   "pow_audited_through": 612300,
//!   "audit_unfinished": 45
//! }
//! ```
//!
//! * `tip`: local header-store tip height after the last pass (0 = nothing
//!   landed).
//! * `synced`: §5.13 verdict of the final pass — `true` only when ≥ 3
//!   handshaked peers on ≥ 2 distinct /16s agree within 2 blocks of our tip.
//! * `tip_peers`: handshaked peers whose announced tip is within 2 blocks of
//!   our tip (the §5.13 eligible set) in the final pass.
//! * `sixteen_groups`: distinct /16 prefixes among those peers.
//! * `time_ms`: total wall-clock milliseconds for the whole probe.
//! * `bytes`: bytes read over the wire by the segment fetcher (all passes).
//! * `phase_events`: SyncProgress phase transitions recorded by the driver
//!   (cumulative across passes).
//! * `pow_audited_through`: the driver's persisted PoW-audit mark of the last
//!   completed pass (P4-G-F2): the highest stored height whose whole prefix
//!   is audit-verified. `synced` does not wait for it to reach the tip — the
//!   audits keep running in the policy's pool and the next run collects them.
//! * `audit_unfinished`: items still queued/running in that pool at exit
//!   (0 = fully audited or rolled back); a later run resumes the audit
//!   (P3-H3 decision 4).
//!
//! On a loopback-only cluster (one /16) `synced` stays `false` by design;
//! acceptance there is tip-follow plus this shape.
//!
//! # Exit code
//!
//! 0 iff `synced == true`; 1 otherwise (not synced in time, no usable peers,
//! or a sync error). Usage/seed errors exit non-zero with the message on
//! stderr. `main` returns `Result` rather than calling
//! `std::process::exit` (workspace rule).
//!
//! # Flags
//!
//! * `--seeds PATH` (required) — seed list file.
//! * `--checkpoint {newest|birthday}` (required, mainnet) — start at the
//!   newest embedded checkpoint, or at the newest checkpoint ≤ birthday − 1
//!   day (the probe uses *now* as the birthday; a wallet passes its own).
//!   Ignored on regtest (start from genesis).
//! * `--chain {mainnet|regtest}` (default `mainnet`) — network magic,
//!   genesis hash, default port and the A4 policy table.
//! * `--dir PATH` (default `./sync-probe-dir`) — store directory.
//! * `--deadline-ms N` (default 300000) — total wall-clock budget for all
//!   passes combined.
//! * `--socks5 HOST:PORT` — route every connection through this proxy.
//! * `--timeout-ms N` (default 10000) — per-peer connect/handshake deadline.

use std::fmt;
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rl_p2p::peer::handshake::{Handshake, HandshakeConfig, HandshakeError};
use rl_p2p::peer::manager::{BadData, CandidateSource, PeerManager};
use rl_p2p::peer::transport::{Endpoint, Proxy, connect};
use rl_primitives::block::BlockHeader;
use rl_primitives::network::{Chain, Params};
use rl_spv::peers::SqliteAddressStore;
use rl_spv::pow::pool::{AuditPool, pool_size};
use rl_spv::pow::verify::{PeerBanHook, PolicyEngine, PowPolicy};
use rl_spv::store::{CheckpointTable, Store};
use rl_spv::sync::{GhostRiderHasher, PeerTip, SyncDriver, SyncError, SyncMode, TcpSegmentFetcher};

const USAGE: &str = "usage: sync_probe --seeds PATH --checkpoint newest|birthday \\\n                 [--chain mainnet|regtest] [--dir PATH] \\\n                 [--deadline-ms N] [--socks5 HOST:PORT] [--timeout-ms N]";

/// Why the probe ended non-zero. `main` returns this so the runtime exits
/// non-zero (see the module docs).
#[derive(Debug)]
enum ProbeError {
    /// Usage or seed-file error.
    Usage(String),
    /// The run finished but never reached the §5.13 agreement.
    NotSynced,
    /// The driver reported a hard failure.
    Sync(String),
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(m) => write!(f, "{m}"),
            Self::NotSynced => write!(f, "deadline reached without tip agreement (synced=false)"),
            Self::Sync(m) => write!(f, "sync error: {m}"),
        }
    }
}

impl From<SyncError> for ProbeError {
    fn from(e: SyncError) -> Self {
        ProbeError::Sync(e.to_string())
    }
}

/// Decode a 160-char hex string into its 80 bytes — the committed table's
/// pre-header encoding (`checkpoints_mainnet.json` `headers`). Typed error
/// on any malformed input; never a panic.
fn decode_hex160(s: &str) -> Result<Vec<u8>, ProbeError> {
    let b = s.as_bytes();
    if b.len() != 160 {
        return Err(ProbeError::Usage(format!(
            "header hex is {} chars, expected 160",
            b.len()
        )));
    }
    let nib = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(80);
    for pair in b.chunks(2) {
        let hi = nib(pair[0])
            .ok_or_else(|| ProbeError::Usage("non-hex character in header".to_string()))?;
        let lo = nib(pair[1])
            .ok_or_else(|| ProbeError::Usage("non-hex character in header".to_string()))?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

struct Args {
    seeds_path: String,
    newest: bool,
    chain: Chain,
    dir: PathBuf,
    deadline: Duration,
    socks5: Option<SocketAddr>,
    timeout: Duration,
}

fn value(args: &[String], flag: &str, i: &mut usize) -> Result<String, ProbeError> {
    *i += 1;
    let v = args
        .get(*i)
        .cloned()
        .ok_or_else(|| ProbeError::Usage(format!("{flag} needs a value (see usage)")))?;
    *i += 1; // step past the value: the loop top re-reads args[*i] as the next flag
    Ok(v)
}

fn parse_args() -> Result<Args, ProbeError> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0usize;
    let mut seeds_path: Option<String> = None;
    let mut checkpoint: Option<bool> = None; // true = newest, false = birthday
    let mut chain = Chain::Mainnet;
    let mut dir = PathBuf::from("./sync-probe-dir");
    let mut deadline_ms: u64 = 300_000;
    let mut socks5: Option<String> = None;
    let mut timeout_ms: u64 = 10_000;

    while i < args.len() {
        let flag = args[i].as_str();
        match flag {
            "--seeds" => seeds_path = Some(value(&args, "--seeds", &mut i)?),
            "--checkpoint" => {
                let v = value(&args, "--checkpoint", &mut i)?;
                checkpoint = Some(match v.as_str() {
                    "newest" => true,
                    "birthday" => false,
                    other => {
                        return Err(ProbeError::Usage(format!(
                            "`--checkpoint` is `newest` or `birthday`, got `{other}`"
                        )));
                    }
                });
            }
            "--chain" => {
                let v = value(&args, "--chain", &mut i)?;
                chain = match v.as_str() {
                    "mainnet" => Chain::Mainnet,
                    "regtest" => Chain::Regtest,
                    other => {
                        return Err(ProbeError::Usage(format!(
                            "`--chain` is `mainnet` or `regtest`, got `{other}`"
                        )));
                    }
                };
            }
            "--dir" => dir = PathBuf::from(value(&args, "--dir", &mut i)?),
            "--deadline-ms" => {
                deadline_ms = value(&args, "--deadline-ms", &mut i)?
                    .parse()
                    .map_err(|_| {
                        ProbeError::Usage("--deadline-ms must be an integer".to_string())
                    })?;
            }
            "--socks5" => socks5 = Some(value(&args, "--socks5", &mut i)?),
            "--timeout-ms" => {
                timeout_ms = value(&args, "--timeout-ms", &mut i)?.parse().map_err(|_| {
                    ProbeError::Usage("--timeout-ms must be an integer".to_string())
                })?;
            }
            other => {
                return Err(ProbeError::Usage(format!(
                    "unknown flag `{other}`\n{USAGE}"
                )));
            }
        }
    }

    let socks5 = match socks5 {
        Some(s) => Some(
            s.parse::<SocketAddr>()
                .map_err(|_| ProbeError::Usage(format!("`{s}` is not host:port")))?,
        ),
        None => None,
    };
    Ok(Args {
        seeds_path: seeds_path
            .ok_or_else(|| ProbeError::Usage("--seeds is required".to_string()))?,
        newest: checkpoint.ok_or_else(|| {
            ProbeError::Usage("--checkpoint newest|birthday is required".to_string())
        })?,
        chain,
        dir,
        deadline: Duration::from_millis(deadline_ms),
        socks5,
        timeout: Duration::from_millis(timeout_ms),
    })
}

/// One seed line → endpoint (host + port, port defaulted from the chain).
struct Seed {
    host: String,
    port: u16,
    display: String,
}

fn load_seeds(path: &str, default_port: u16) -> Result<Vec<Seed>, ProbeError> {
    let text = fs::read_to_string(path)
        .map_err(|e| ProbeError::Usage(format!("cannot read seeds file `{path}`: {e}")))?;
    let mut seeds = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let port: u16 = match line.rsplit_once(':') {
            Some((_h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() => p
                .parse()
                .map_err(|_| ProbeError::Usage(format!("port `{p}` out of range in `{line}`")))?,
            _ => default_port,
        };
        let (host, display) = match line.rsplit_once(':') {
            Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() => {
                (h.to_string(), format!("{h}:{port}"))
            }
            _ => (line.to_string(), format!("{line}:{port}")),
        };
        seeds.push(Seed {
            display,
            host,
            port,
        });
    }
    Ok(seeds)
}

/// Ban-hook seam for the audit pool: the pool runs on its own threads, so the
/// hook records `(peer, height)` pairs and the probe applies them to the
/// `PeerManager` after each pass.
#[derive(Default)]
struct ProbeBanHook {
    recorded: Mutex<Vec<(String, u64)>>,
}

impl PeerBanHook for ProbeBanHook {
    fn ban(&self, peer: &str, height: u64) {
        let Ok(mut rec) = self.recorded.lock() else {
            return;
        };
        rec.push((peer.to_string(), height));
    }
}

fn now_unix() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as u32
}

/// Handshake every seed concurrently; return (endpoint, announced height,
/// per-peer wall ms). A failed handshake yields `height = None`.
///
/// P4-G-F2 decision 3: one dead seed must not stall a pass. Once 8 seeds
/// have answered (success or failure), the rest get a shared 2 s grace; when
/// it runs out the pass goes on without them — their tasks keep running in
/// the background and any late result is discarded.
async fn handshake_all(
    seeds: &[Seed],
    params: &Params,
    proxy: &Proxy,
    timeout: Duration,
) -> Vec<(Endpoint, Option<u64>, u64)> {
    const ANSWERS_BEFORE_GRACE: usize = 8;
    const GRACE: Duration = Duration::from_secs(2);
    let cfg = HandshakeConfig::from_params(params);
    let mut handles = Vec::new();
    for seed in seeds {
        let ep = Endpoint::new(seed.host.clone(), seed.port);
        let cfg = cfg.clone();
        let proxy = *proxy;
        handles.push(tokio::spawn(async move {
            let t0 = Instant::now();
            let result = async {
                let transport = connect(&ep, proxy, timeout).await?;
                let mut hs = Handshake::new(transport, cfg);
                let info = hs.start(timeout).await?;
                Ok::<_, HandshakeError>(info)
            }
            .await;
            let ms = t0.elapsed().as_millis() as u64;
            (ep, result, ms)
        }));
    }
    let mut out = Vec::with_capacity(handles.len());
    let mut answered = 0usize;
    let mut grace: Option<Instant> = None;
    for (seed, handle) in seeds.iter().zip(handles) {
        // While the grace is pending, wait at most until it runs out; once
        // it has, do not wait at all (the pass goes on).
        let wait = grace.and_then(|g| (g > Instant::now()).then_some(g - Instant::now()));
        let fut = async {
            handle.await.unwrap_or_else(|e| {
                eprintln!(
                    "sync_probe: {}: probe task did not finish: {e}",
                    seed.display
                );
                (
                    Endpoint::new(seed.host.clone(), seed.port),
                    Err(HandshakeError::Cancelled),
                    0,
                )
            })
        };
        let (ep, result, ms) = match wait {
            Some(d) => match tokio::time::timeout(d, fut).await {
                Ok(t) => t,
                Err(_) => {
                    eprintln!(
                        "sync_probe: {}: handshake grace ran out — going on without it",
                        seed.display
                    );
                    (
                        Endpoint::new(seed.host.clone(), seed.port),
                        Err(HandshakeError::Cancelled),
                        0,
                    )
                }
            },
            None => fut.await,
        };
        answered += 1;
        if answered == ANSWERS_BEFORE_GRACE && grace.is_none() {
            grace = Some(Instant::now() + GRACE);
        }
        match result {
            Ok(info) => {
                let height = info.starting_height.map(|h| h.max(0) as u64).unwrap_or(0);
                out.push((ep, Some(height), ms));
            }
            Err(err) => {
                eprintln!("sync_probe: {}: {err}", seed.display);
                out.push((ep, None, ms));
            }
        }
    }
    out
}

#[tokio::main]
async fn main() -> Result<(), ProbeError> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.iter().any(|a| matches!(a.as_str(), "--help" | "-h")) {
        println!("{USAGE}");
        return Ok(());
    }
    let args = parse_args()?;
    let params = Params::for_chain(args.chain);
    let np = if args.chain == Chain::Mainnet {
        rl_spv::params::MAINNET
    } else {
        rl_spv::params::REGTEST
    };

    let seeds = load_seeds(&args.seeds_path, params.ports.p2p)?;
    if seeds.is_empty() {
        return Err(ProbeError::Usage(format!(
            "seeds file `{}` contains no peers",
            args.seeds_path
        )));
    }
    fs::create_dir_all(&args.dir).map_err(|e| {
        ProbeError::Usage(format!("cannot create dir `{}`: {e}", args.dir.display()))
    })?;

    // Address book over the `peers` table (created alongside chain.sqlite).
    let addr_store = SqliteAddressStore::open(&args.dir.join("chain.sqlite"))
        .map_err(|e| ProbeError::Sync(format!("address store: {e}")))?;
    let mut mgr = PeerManager::new(addr_store);
    let endpoints: Vec<Endpoint> = seeds
        .iter()
        .map(|s| Endpoint::new(s.host.clone(), s.port))
        .collect();
    mgr.add_candidates(&endpoints, CandidateSource::Seed);

    let proxy = args.socks5.map(Proxy::Socks5).unwrap_or(Proxy::None);
    let mut fetcher =
        TcpSegmentFetcher::new(params.magic).with_read_timeout(Duration::from_secs(60));
    if let Some(socks5) = args.socks5 {
        fetcher = fetcher.with_proxy(socks5);
    }
    let pool = AuditPool::with_threads(
        pool_size(std::thread::available_parallelism().map_or(4, |p| p.get())),
        Arc::new(GhostRiderHasher),
    )
    .map_err(|e| ProbeError::Sync(format!("audit pool: {e}")))?;
    let ban_hook = Arc::new(ProbeBanHook::default());
    let policy = PowPolicy::new(PolicyEngine::new(false), pool, ban_hook.clone())
        .map_err(|e| ProbeError::Sync(format!("tip-window gate pool: {e}")))?;
    let mut driver = SyncDriver::new(np, policy, fetcher, params.genesis_hash);

    // Resolve the base: mainnet uses the generated checkpoint table
    // (`checkpoints_mainnet.json`, written by this card's `gen_checkpoints`
    // run: every 10k blocks + Core's five off-grid heights, newest row
    // ~1,460,000). It is passed as `cps_override` so the driver resolves
    // against the generated table — the six-entry embedded list tops out at
    // 1,352,257 and cannot serve `--checkpoint newest`. Regtest starts from
    // genesis and never reaches a checkpoint boundary (tip << first
    // boundary), so the store's table is used as-is (`cps_override: None`).
    const TABLE_JSON: &str = include_str!("../../checkpoints_mainnet.json");
    let (mode, cps, cold_base, pre_headers): (
        SyncMode,
        Option<CheckpointTable>,
        u64,
        Vec<BlockHeader>,
    ) = match args.chain {
        Chain::Mainnet => {
            let table: rl_spv::gen_checkpoints::MainnetTable = serde_json::from_str(TABLE_JSON)
                .map_err(|e| ProbeError::Sync(format!("checkpoints table: {e}")))?;
            table
                .validate()
                .map_err(|e| ProbeError::Sync(format!("checkpoints table: {e}")))?;
            let rows = table
                .to_checkpoints()
                .map_err(|e| ProbeError::Sync(format!("checkpoints table: {e}")))?;
            let cps = CheckpointTable::load(&rows).map_err(|e| ProbeError::Sync(e.to_string()))?;
            let base = if args.newest {
                cps.latest().map_or(0, |c| c.height)
            } else {
                let cutoff = now_unix().saturating_sub(86_400);
                cps.as_slice()
                    .iter()
                    .filter(|c| c.time <= cutoff)
                    .map(|c| c.height)
                    .max()
                    .unwrap_or(0)
            };
            let mode = if args.newest {
                SyncMode::Newest
            } else {
                SyncMode::Birthday(now_unix() as u64)
            };
            // Warm window (PLAN §5.4): the table embeds the 60 headers
            // preceding its newest checkpoint; decode them so a cold start
            // can seed them into the dat (opened 60 records below the base)
            // and the DGW window is full at the first diffbits gate. Any
            // other base has no embedded window — A5-1's degenerate window
            // and A3's fail-closed powLimit gate apply as before.
            let mut pre_headers = Vec::new();
            if Some(base) == table.newest_checkpoint() && !table.headers.is_empty() {
                let decoded: Vec<Vec<u8>> = table
                    .headers
                    .iter()
                    .map(|s| decode_hex160(s))
                    .collect::<Result<_, _>>()?;
                let raw = decoded.concat();
                pre_headers = (0..decoded.len())
                    .map(|i| rl_spv::gen_checkpoints::decode_header_at(&raw, i))
                    .collect::<Result<_, _>>()
                    .map_err(|e| ProbeError::Sync(format!("checkpoints table: {e}")))?;
            }
            (mode, Some(cps), base, pre_headers)
        }
        Chain::Regtest => (SyncMode::Base(0), None, 0, Vec::new()),
    };
    let cps_override: Option<&CheckpointTable> = cps.as_ref();

    let start = Instant::now();
    let overall_deadline = start + args.deadline;
    let mut synced = false;
    let mut last_tip_peers = 0usize;
    let mut last_sixteen = 0u64;
    let mut last_phase_events = 0u64;
    // P4-G-F2 decision 4: the persisted `pow_audited_through` mark of the
    // last completed pass (each run persists it in step 7; a failed pass
    // leaves the previous run's mark in place).
    let mut pow_audited_through = 0u64;
    const MAX_PASSES: u32 = 32;

    for pass in 1..=MAX_PASSES {
        let remaining = overall_deadline - start;
        if remaining.is_zero() {
            break;
        }
        let now = now_unix();
        eprintln!("sync_probe: pass {pass}: handshaking {} peers", seeds.len());
        let t_h = Instant::now();
        let results = handshake_all(&seeds, &params, &proxy, args.timeout).await;
        let mut tips = Vec::new();
        for (ep, height, ms) in &results {
            if let Some(h) = height {
                // Bookkeeping only: a full slot never disqualifies a good peer.
                let _ = mgr.mark_connected(ep, *ms, now);
                tips.push(PeerTip {
                    endpoint: ep.clone(),
                    height: *h,
                });
            }
        }
        if tips.is_empty() {
            return Err(ProbeError::Usage(
                "no peer completed a handshake".to_string(),
            ));
        }
        eprintln!(
            "sync_probe: pass {pass}: handshake {} ms ({} ok)",
            t_h.elapsed().as_millis(),
            tips.len()
        );

        let pre_window_base = cold_base.saturating_sub(pre_headers.len() as u64);
        let mut store = match Store::open(&args.dir) {
            Ok(s) => s,
            // First pass: SqliteAddressStore already created chain.sqlite with
            // no checkpoint rows — open_cold seeds them on a cold DB. With a
            // non-empty warm window the dat opens 60 records below the base
            // so the pre-headers precede the base record.
            Err(_) => Store::open_cold(&args.dir, pre_window_base)
                .map_err(|e| ProbeError::Sync(e.to_string()))?,
        };
        // Top up the embedded pre-headers (PLAN §5.4). Idempotent across
        // crashes: the dat's records are contiguous from record 0, so a
        // partially seeded store resumes where it stopped, and the driver
        // only appends the base header once the full window is in place.
        // A dat whose base is not the pre-window base (another run's layout)
        // is left untouched — the window then degenerates as in A5-1.
        let dbase = store.dat.base_height();
        if !pre_headers.is_empty() && dbase == pre_window_base {
            let target = pre_headers.len() as u64;
            let have = store
                .dat
                .tip_height()
                .map_or(0, |t| (t - dbase + 1).min(target));
            for (i, hdr) in pre_headers.iter().enumerate().skip(have as usize) {
                let h = store
                    .dat
                    .append(hdr)
                    .map_err(|e| ProbeError::Sync(format!("pre-header seed: {e}")))?;
                let expect = dbase + i as u64;
                if h != expect {
                    return Err(ProbeError::Sync(format!(
                        "pre-header seed wrote height {h}, expected {expect}"
                    )));
                }
            }
        }
        // A freshly seeded store's tip sits one record below the base (the
        // pre-headers only) — it still cold-starts from the base (the
        // driver fetches and appends the base header as the next record).
        // Any other tip below the base keeps the driver's ResumeBelowBase
        // guard (foreign dat layout), unchanged from A5-1.
        let resume_from = store.dat.tip_height().filter(|&t| t >= cold_base);

        let t_s = Instant::now();
        let result = driver
            .run(
                &mut store,
                &endpoints,
                &tips,
                &rl_spv::sync::RunRequest {
                    cps_override,
                    mode,
                    resume_from,
                    deadline: Some(start + remaining),
                },
            )
            .await;

        // Apply bans (sync gate + audit-pool hook) to the address book.
        if let Ok(report) = &result {
            for b in report.bans.entries() {
                let _ = mgr.ban(&b.endpoint, b.reason, now);
            }
            if let Ok(mut rec) = ban_hook.recorded.lock() {
                for (peer_str, _height) in rec.drain(..) {
                    if let Ok(ep) = Endpoint::parse(&peer_str) {
                        let _ = mgr.ban(&ep, BadData::InvalidPowTipWindow, now);
                    }
                }
            }
            let _ = mgr.persist(now);
        }

        match result {
            Ok(report) => {
                last_tip_peers = report.decision.eligible.len();
                last_sixteen = report.decision.sixteen_groups;
                last_phase_events = report.progress.phase_events;
                pow_audited_through = report.pow_audited_through;
                for w in &report.decision.warnings {
                    eprintln!("sync_probe: warning: {w}");
                }
                eprintln!(
                    "sync_probe: pass {pass}: sync {} ms",
                    t_s.elapsed().as_millis()
                );
                eprintln!(
                    "sync_probe: pass {pass}: tip={} target={} synced={} eta={:?}",
                    report.progress.height,
                    report.decision.target,
                    report.decision.synced,
                    report.progress.eta
                );
                if report.decision.synced {
                    synced = true;
                    break;
                }
            }
            Err(SyncError::Deadline) => {
                eprintln!("sync_probe: pass {pass}: deadline inside the run");
                if start.elapsed() >= args.deadline {
                    break;
                }
            }
            Err(e) => return Err(ProbeError::Sync(e.to_string())),
        }
    }

    // Final tip straight from the store.
    let tip = match Store::open(&args.dir) {
        Ok(s) => s.dat.tip_height().unwrap_or(0),
        Err(_) => 0,
    };
    let total_ms = start.elapsed().as_millis() as u64;
    let bytes = driver.bytes_fetched();
    // P4-G-F2 decision 4: how much of the post-checkpoint audit is still in
    // flight in the policy's pool when the probe exits (0 = fully audited,
    // or a failed rollback). A fresh `rl-cli sync` run collects these and
    // advances the mark (P3-H3 decision 4).
    let audit_unfinished = driver.policy().pending_items();

    let mut out = String::new();
    out.push_str("{\n");
    out.push_str(&format!("  \"tip\": {tip},\n"));
    out.push_str(&format!("  \"synced\": {},\n", synced));
    out.push_str(&format!("  \"tip_peers\": {last_tip_peers},\n"));
    out.push_str(&format!("  \"sixteen_groups\": {last_sixteen},\n"));
    out.push_str(&format!("  \"time_ms\": {total_ms},\n"));
    out.push_str(&format!("  \"bytes\": {bytes},\n"));
    out.push_str(&format!("  \"phase_events\": {last_phase_events},\n"));
    out.push_str(&format!(
        "  \"pow_audited_through\": {pow_audited_through},\n"
    ));
    out.push_str(&format!("  \"audit_unfinished\": {audit_unfinished}\n"));
    out.push_str("}\n");
    print!("{out}");

    if synced {
        Ok(())
    } else {
        Err(ProbeError::NotSynced)
    }
}
