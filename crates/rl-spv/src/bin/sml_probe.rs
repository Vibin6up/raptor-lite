#![forbid(unsafe_code)]
//! `sml_probe` — sync headers in new-wallet mode, then the smartnode list to
//! `tip − 8` (PLAN §5.6), and report the quorum state as JSON (the SML half
//! of `mainnet-ro`; P3-A6 wraps this bin, so the output shape below is a
//! **frozen contract** — change it only with a card that re-runs P3-A6).
//!
//! # What it does
//!
//! 1. Loads the seed file and opens (or creates) the store in `--dir`
//!    (`chain.sqlite` + `headers.dat`).
//! 2. Handshakes every seed concurrently (A1 transport) and runs the header
//!    sync driver (`sync_probe`'s pattern: mainnet cold-starts from the
//!    newest embedded checkpoint with the §5.4 warm window, regtest from
//!    genesis) in passes until the deadline or a synced verdict.
//! 3. With the final header tip `T`, resolves the SML state at
//!    `height = T − 8` (`SmlSync::state_at`): served from the newest stored
//!    snapshot at or below `height` when covered (zero fetches), else one
//!    jump diff `getmnlistd(base, block(height))` fetched round-robin over
//!    the seeded peers and verified against the stored header (`apply_diff`
//!    — both coinbase root checks).
//! 4. When step 3 was served from a snapshot the run did not itself fetch,
//!    the roots are still verified: one fresh diff from the state's base
//!    block to `block(height)` is fetched and both coinbase roots checked
//!    (`SmlSync::verify_against`).
//!
//! With `--from-snapshot PATH` the run takes the restart path a wallet
//! takes after being closed for a while (P6-W5a, Fable P5 028 item 2):
//! the blob at `PATH` (a serialized `SmlState` at a fixed height `H` —
//! `test-vectors/sml/snapshot-<H>.bin`) becomes the store's latest
//! snapshot, then
//!
//! * one incremental diff extends it to `W = height − 50` (verified —
//!   both coinbase roots — against the stored header at `W`), and
//! * `SmlSync::run` walks `W + 1 ..= height` one diff per block, each
//!   verified against its stored header.
//!
//! When the fixture already covers `height` (the chain has not moved on),
//! both roots are verified at `height` with a fresh diff instead, and
//! nothing is walked. The JSON gains `snapshot_height`, `walk_start` and
//! `walked` (the number of per-block diffs applied) in that mode.
//!
//! # Seed file format (`--seeds path`)
//!
//! One peer per line, `host[:port]` (IPv4/IPv6 literal or hostname); a line
//! without a port uses the chain's default P2P port (`Params::ports.p2p`:
//! 10226 mainnet, 19899 regtest). Blank lines and `#` comments ignored.
//! Mainnet peers must be on port 10226 only (AGENTS rule).
//!
//! # Output (stdout, one JSON object)
//!
//! ```json
//! {
//!   "height": 1460000,
//!   "entries": 42,
//!   "quorums_by_type": {"1": 2, "2": 2},
//!   "mn_root_ok": true,
//!   "quorum_root_ok": true,
//!   "ms": 213400
//! }
//! ```
//!
//! * `height`: the SML height verified — header tip minus
//!   `sml::FINALITY_DELAY` (8).
//! * `entries`: smartnode entries in the resolved state.
//! * `quorums_by_type`: active commitments per LLMQ type (stringified type
//!   → count) in the resolved state.
//! * `mn_root_ok`: the coinbase smartnode-list Merkle root verifies at
//!   `height`.
//! * `quorum_root_ok`: the coinbase quorum-commitment-set Merkle root
//!   verifies at `height`.
//! * `ms`: total wall-clock milliseconds (headers + SML).
//!
//! Snapshot mode (`--from-snapshot`) adds three fields:
//!
//! * `snapshot_height`: the fixture's height `H`.
//! * `walk_start`: the height the per-block walk extends from —
//!   `W = height − 50` when the fixture sits below `W`, else the
//!   fixture's own height; `height − walk_start == walked`.
//! * `walked`: the number of per-block diffs applied (`height − W` when
//!   the fixture is below `W`, else `height − H`).
//!
//! # Exit code
//!
//! 0 iff both roots verify (`mn_root_ok` and `quorum_root_ok` are true);
//! 1 otherwise (roots fail, tip too low for an SML target, no usable peers,
//! or a sync error). The JSON is printed before the non-zero exit so a
//! consumer can always parse it. Usage/seed errors exit non-zero with the
//! message on stderr. `main` returns `Result` rather than calling
//! `std::process::exit` (workspace rule).
//!
//! # Flags
//!
//! * `--seeds PATH` (required) — seed list file.
//! * `--chain {mainnet|regtest}` (default `mainnet`) — network magic,
//!   genesis hash, default port and the A4 policy table.
//! * `--dir PATH` (default `./sml-probe-dir`) — store directory.
//! * `--from-snapshot PATH` — restart mode (P6-W5a): load the serialized
//!   `SmlState` at `PATH` as the starting state, extend it to `height`
//!   with one incremental diff plus a per-block walk of the last 50 blocks
//!   (see above). The blob must deserialize to a state below `height`.
//! * `--deadline-ms N` (default 300000) — total wall-clock budget for the
//!   header passes combined; the SML fetch runs after the deadline.
//! * `--socks5 HOST:PORT` — route every connection through this proxy.
//! * `--timeout-ms N` (default 10000) — per-peer connect/handshake deadline.
//!   The SML fetcher uses a 120 s read deadline per frame (full mainnet
//!   diffs are multi-megabyte).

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
use rl_spv::sml::store::SmlStore;
use rl_spv::sml::{FINALITY_DELAY, SliceHeaders, SmlState, SmlSync, TcpMnListFetcher};
use rl_spv::store::{CheckpointTable, Store};
use rl_spv::sync::{GhostRiderHasher, PeerTip, SyncDriver, SyncError, SyncMode, TcpSegmentFetcher};

const USAGE: &str = "usage: sml_probe --seeds PATH \\\n                 [--chain mainnet|regtest] [--dir PATH] \\\n                 [--from-snapshot PATH] \\\n                 [--deadline-ms N] [--socks5 HOST:PORT] [--timeout-ms N]";

/// Why the probe ended non-zero. `main` returns this so the runtime exits
/// non-zero (see the module docs).
#[derive(Debug)]
enum ProbeError {
    /// Usage or seed-file error.
    Usage(String),
    /// The header tip is too low for an SML target (`tip − 8`).
    TipTooLow(u64),
    /// The driver reported a hard failure.
    Sync(String),
    /// The SML fetch/verify failed.
    Sml(String),
    /// Headers landed but a coinbase root mismatched.
    RootsNotVerified,
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(m) => write!(f, "{m}"),
            Self::TipTooLow(t) => {
                write!(
                    f,
                    "header tip {t} is too low for an SML target (need > {FINALITY_DELAY})"
                )
            }
            Self::Sync(m) => write!(f, "sync error: {m}"),
            Self::Sml(m) => write!(f, "sml error: {m}"),
            Self::RootsNotVerified => write!(f, "a coinbase root failed to verify"),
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
    chain: Chain,
    dir: PathBuf,
    /// `--from-snapshot PATH`: the serialized `SmlState` to resume from
    /// (P6-W5a restart mode); `None` for the plain full/jump path.
    snapshot_path: Option<PathBuf>,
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
    let mut chain = Chain::Mainnet;
    let mut dir = PathBuf::from("./sml-probe-dir");
    let mut snapshot_path: Option<PathBuf> = None;
    let mut deadline_ms: u64 = 300_000;
    let mut socks5: Option<String> = None;
    let mut timeout_ms: u64 = 10_000;

    while i < args.len() {
        let flag = args[i].as_str();
        match flag {
            "--seeds" => seeds_path = Some(value(&args, "--seeds", &mut i)?),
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
            "--from-snapshot" => {
                snapshot_path = Some(PathBuf::from(value(&args, "--from-snapshot", &mut i)?))
            }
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
        chain,
        dir,
        snapshot_path,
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
async fn handshake_all(
    seeds: &[Seed],
    params: &Params,
    proxy: &Proxy,
    timeout: Duration,
) -> Vec<(Endpoint, Option<u64>, u64)> {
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
    for (seed, handle) in seeds.iter().zip(handles) {
        let (ep, result, ms) = handle.await.unwrap_or_else(|e| {
            eprintln!(
                "sml_probe: {}: probe task did not finish: {e}",
                seed.display
            );
            (
                Endpoint::new(seed.host.clone(), seed.port),
                Err(HandshakeError::Cancelled),
                0,
            )
        });
        match result {
            Ok(info) => {
                let height = info.starting_height.map(|h| h.max(0) as u64).unwrap_or(0);
                out.push((ep, Some(height), ms));
            }
            Err(err) => {
                eprintln!("sml_probe: {}: {err}", seed.display);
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

    // New-wallet mode (PLAN §5.6): mainnet cold-starts from the newest
    // generated checkpoint (the table embeds its 60-header warm window —
    // PLAN §5.4); regtest starts from genesis.
    const TABLE_JSON: &str = include_str!("../../checkpoints_mainnet.json");
    let (mode, cps, cold_base, pre_headers): (
        SyncMode,
        Option<CheckpointTable>,
        u64,
        Vec<rl_primitives::block::BlockHeader>,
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
            let base = cps.latest().map_or(0, |c| c.height);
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
            (SyncMode::Newest, Some(cps), base, pre_headers)
        }
        Chain::Regtest => (SyncMode::Base(0), None, 0, Vec::new()),
    };
    let cps_override: Option<&CheckpointTable> = cps.as_ref();

    let start = Instant::now();
    let overall_deadline = start + args.deadline;
    const MAX_PASSES: u32 = 32;

    for pass in 1..=MAX_PASSES {
        let remaining = overall_deadline - start;
        if remaining.is_zero() {
            break;
        }
        let now = now_unix();
        eprintln!("sml_probe: pass {pass}: handshaking {} peers", seeds.len());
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
            "sml_probe: pass {pass}: handshake {} ms ({} ok)",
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
                eprintln!(
                    "sml_probe: pass {pass}: sync {} ms",
                    t_s.elapsed().as_millis()
                );
                eprintln!(
                    "sml_probe: pass {pass}: tip={} target={} synced={}",
                    report.progress.height, report.decision.target, report.decision.synced
                );
                if report.decision.synced {
                    break;
                }
            }
            Err(SyncError::Deadline) => {
                eprintln!("sml_probe: pass {pass}: deadline inside the run");
                if start.elapsed() >= args.deadline {
                    break;
                }
            }
            Err(e) => return Err(ProbeError::Sync(e.to_string())),
        }
    }

    // Final tip straight from the store; the SML target sits FINALITY_DELAY
    // blocks behind it (the §5.6 finality window).
    let mut store = Store::open(&args.dir).map_err(|e| ProbeError::Sync(e.to_string()))?;
    let tip = store.dat.tip_height().unwrap_or(0);
    if tip <= FINALITY_DELAY {
        return Err(ProbeError::TipTooLow(tip));
    }
    let height = tip - FINALITY_DELAY;
    eprintln!("sml_probe: headers done (tip={tip}); resolving SML at height {height}");

    // SML phase: resolve the state at `height` (snapshot-covered: served,
    // else one verified jump diff), then actively verify both coinbase
    // roots — a fresh fetch when the run did not verify it itself. In
    // snapshot mode (`--from-snapshot`, P6-W5a) the committed fixture is
    // the starting state instead: one incremental diff to `height − 50`,
    // then a per-block walk of the last 50 blocks, every diff verified
    // against its stored header.
    let mut sml_fetcher =
        TcpMnListFetcher::new(params.magic).with_read_timeout(Duration::from_secs(120));
    if let Some(socks5) = args.socks5 {
        sml_fetcher = sml_fetcher.with_proxy(socks5);
    }
    let sml = SmlSync::with_fetcher(sml_fetcher);

    let t_m = Instant::now();
    let mut snapshot_height: Option<u64> = None;
    let mut walk_start: Option<u64> = None;
    let mut walked: u32 = 0;
    // `Store::db()` and `Store::read_header` both take `&mut`, so every
    // header read happens before the db handle is taken, inside each arm.
    let (state, mn_ok, q_ok): (SmlState, bool, bool) = match &args.snapshot_path {
        Some(path) => {
            let blob = fs::read(path).map_err(|e| {
                ProbeError::Usage(format!("cannot read snapshot `{}`: {e}", path.display()))
            })?;
            let fixture = SmlState::deserialize(&blob)
                .map_err(|e| ProbeError::Sml(format!("snapshot `{}`: {e}", path.display())))?;
            snapshot_height = Some(fixture.height() as u64);
            eprintln!(
                "sml_probe: snapshot {} -> height {} ({} entries, {} quorum type(s))",
                path.display(),
                fixture.height(),
                fixture.entries().len(),
                fixture.llmq_types().len()
            );
            const WALK_BLOCKS: u64 = 50;
            let w = height.saturating_sub(WALK_BLOCKS);
            if fixture.height() as u64 >= height {
                // The chain has not moved past the fixture: nothing to walk;
                // both roots are verified at `height` with a fresh diff.
                let header = store.read_header(height).ok_or_else(|| {
                    ProbeError::Sml(format!("header at {height} missing from the store"))
                })?;
                let pairs = vec![(height, header)];
                let headers = SliceHeaders::new(&pairs);
                let db = store.db();
                SmlStore::save(db, &fixture).map_err(|e| ProbeError::Sml(e.to_string()))?;
                walk_start = Some(height);
                let (mn, q) = sml
                    .verify_against(&headers, &fixture, height, &endpoints)
                    .await
                    .map_err(|e| ProbeError::Sml(e.to_string()))?;
                (fixture, mn, q)
            } else {
                // Headers for every height the walk verifies (`lo..=height`).
                let lo = w.max(fixture.height() as u64 + 1);
                let pairs = header_pairs(&mut store, lo, height)?;
                let headers = SliceHeaders::new(&pairs);
                let db = store.db();
                // The fixture becomes the store's latest snapshot:
                // state_at/run resume from it (the wallet's restart path).
                SmlStore::save(db, &fixture).map_err(|e| ProbeError::Sml(e.to_string()))?;
                if w > fixture.height() as u64 {
                    // One incremental diff from the fixture to `w`
                    // (apply_diff verifies both coinbase roots at `w`).
                    sml.state_at(db, &headers, w, &endpoints)
                        .await
                        .map_err(|e| ProbeError::Sml(e.to_string()))?;
                    eprintln!(
                        "sml_probe: incremental diff {} -> {} applied (both roots verified)",
                        fixture.height(),
                        w
                    );
                }
                // Per-block walk: one diff per height, each verified
                // against the stored header (roots included).
                let applied = sml
                    .run(db, &headers, tip, &endpoints)
                    .await
                    .map_err(|e| ProbeError::Sml(e.to_string()))?;
                walked = applied;
                // The walk extends from `height - applied` (the jump-diff
                // target `w` when the fixture sat below it, else the
                // fixture's own height) — the invariant the suite checks.
                walk_start = Some(height.saturating_sub(applied as u64));
                eprintln!(
                    "sml_probe: per-block walk {} -> {}: {} diff(s) applied (each verified)",
                    lo, height, applied
                );
                let st = SmlStore::load_latest(db)
                    .map_err(|e| ProbeError::Sml(e.to_string()))?
                    .ok_or_else(|| ProbeError::Sml("no stored state after the walk".to_string()))?;
                // Every applied diff verified its own roots; the final one
                // did so at `height`.
                (st, true, true)
            }
        }
        None => {
            let header = store.read_header(height).ok_or_else(|| {
                ProbeError::Sml(format!("header at {height} missing from the store"))
            })?;
            let pairs = [(height, header)];
            let headers = SliceHeaders::new(&pairs);
            let db = store.db();
            let (state, fetched) = sml
                .state_at(db, &headers, height, &endpoints)
                .await
                .map_err(|e| ProbeError::Sml(e.to_string()))?;
            let (mn_ok, q_ok) = if fetched {
                // The jump diff was just fetched and verified against the
                // stored header: both roots hold by construction.
                (true, true)
            } else {
                sml.verify_against(&headers, &state, height, &endpoints)
                    .await
                    .map_err(|e| ProbeError::Sml(e.to_string()))?
            };
            (state, mn_ok, q_ok)
        }
    };
    let sml_ms = t_m.elapsed().as_millis() as u64;
    eprintln!(
        "sml_probe: sml phase {} ms (entries={}, quorums={:?})",
        sml_ms,
        state.entries().len(),
        state.llmq_types()
    );

    let total_ms = start.elapsed().as_millis() as u64;
    let mut qbt = String::new();
    for t in state.llmq_types() {
        if !qbt.is_empty() {
            qbt.push(',');
        }
        qbt.push_str(&format!("\"{t}\": {}", state.quorums(t).len()));
    }

    // Snapshot mode appends its fields after the frozen base fields (the
    // plain path's output stays byte-identical).
    let snap_fields = match snapshot_height {
        Some(h) => format!(
            ",\n  \"snapshot_height\": {h},\n  \"walk_start\": {},\n  \"walked\": {walked},",
            walk_start.unwrap_or(h)
        ),
        None => ",\n".to_string(),
    };
    let out = format!(
        "{{\n  \"height\": {height},\n  \"entries\": {},\n  \"quorums_by_type\": {{{qbt}}},\n  \"mn_root_ok\": {mn_ok},\n  \"quorum_root_ok\": {q_ok}{snap_fields}  \"ms\": {total_ms}\n}}\n",
        state.entries().len()
    );
    print!("{out}");

    if mn_ok && q_ok {
        Ok(())
    } else {
        Err(ProbeError::RootsNotVerified)
    }
}

/// The stored headers for every height `lo..=hi` in ascending order
/// (the walk's [`SliceHeaders`] source). Any missing height is a typed
/// error — the header sync reached `tip`, so this should not happen.
fn header_pairs(
    store: &mut Store,
    lo: u64,
    hi: u64,
) -> Result<Vec<(u64, BlockHeader)>, ProbeError> {
    let mut pairs = Vec::with_capacity((hi.saturating_sub(lo) + 1) as usize);
    for h in lo..=hi {
        let hdr = store
            .read_header(h)
            .ok_or_else(|| ProbeError::Sml(format!("header at {h} missing from the store")))?;
        pairs.push((h, hdr));
    }
    Ok(pairs)
}
