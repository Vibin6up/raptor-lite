#![forbid(unsafe_code)]
//! `p2p_probe` — attempt P2P handshakes against a list of seed peers and
//! report reachability as JSON (PLAN §5.3; P2-A1-1).
//!
//! This is the P2P half of `mainnet-ro`; A5-3 wraps this bin, so the output
//! shape below is a **frozen contract** — change it only with a card that
//! re-runs A5-3.
//!
//! # Seed file format (`--seeds path`)
//!
//! One peer per line. Each line is `host[:port]` (IPv4/IPv6 literal or
//! hostname); a line without a port uses the chain's default P2P port
//! (`Params::ports.p2p`: 10226 mainnet, 19899 regtest). Blank lines and
//! `#` comments are ignored.
//!
//! # Output (stdout, one JSON object)
//!
//! ```json
//! {
//!   "total": 5,
//!   "succeeded": 4,
//!   "failed": 1,
//!   "time_ms": 1234,
//!   "per_peer": [
//!     { "addr": "host:port", "ok": true, "ms": 120 }
//!   ],
//!   "sixteen_groups": 3
//! }
//! ```
//!
//! * `total` / `succeeded` / `failed`: seed count, handshake successes,
//!   everything else (connect or handshake failure). `succeeded + failed == total`.
//! * `time_ms`: total wall-clock milliseconds for the whole run
//!   (peers are probed concurrently).
//! * `per_peer`: one entry per seed line, in file order; `ms` is that
//!   peer's own connect+handshake wall time.
//! * `sixteen_groups`: distinct /16 prefixes among *successful* peers.
//!   The prefix is the first two octets of the peer IP when the transport
//!   knows it (direct TCP — the resolved endpoint); behind a SOCKS5 proxy
//!   the seed host string itself is used (no local DNS), so non-IP hosts
//!   each count as their own group.
//!
//! # Exit code
//!
//! 0 iff `succeeded >= --min` (default 3); 1 otherwise — either fewer
//! successes than `--min`, or a usage/seed-file error (the error text is
//! printed to stderr first). The bin's `main` returns `Result` rather than
//! calling `std::process::exit`, which is disallowed workspace-wide
//! (clippy.toml); the runtime maps `Err` to a non-zero exit.
//!
//! # Flags
//!
//! * `--seeds PATH` (required) — seed list file.
//! * `--min N` (default 3) — minimum successful handshakes for exit 0.
//! * `--chain CHAIN` (default `mainnet`) — `mainnet` or `regtest`; picks
//!   the network magic and the default port from frozen `Params`.
//! * `--socks5 HOST:PORT` — route every connection through this SOCKS5
//!   proxy (DNS then resolves on the proxy side).
//! * `--timeout-ms N` (default 10000) — per-peer deadline for connect and
//!   for the handshake phases.
//!
//! Handshake failures (wrong magic, version below the minimum, timeouts, …)
//! are logged to stderr as `p2p_probe: <addr>: <reason>` and counted in
//! `failed`.

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use rl_p2p::peer::handshake::{Handshake, HandshakeConfig, HandshakeError};
use rl_p2p::peer::transport::{Endpoint, Proxy, connect};
use rl_primitives::network::{Chain, Params};

const USAGE: &str = "usage: p2p_probe --seeds PATH [--min N] \
                     [--chain mainnet|regtest] [--socks5 HOST:PORT] \
                     [--timeout-ms N]";

/// Why the probe run ended non-zero. `main` returns this so the runtime
/// exits non-zero (see the module docs).
enum ProbeError {
    /// A usage or seed-file error; the message is the error text.
    Usage(String),
    /// The run finished but fewer than `min` handshakes succeeded.
    Insufficient {
        /// Successful handshakes.
        succeeded: u64,
        /// Required minimum (`--min`).
        min: u64,
    },
}

impl fmt::Debug for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProbeError::Usage(msg) => write!(f, "p2p_probe: {msg}\n{USAGE}"),
            ProbeError::Insufficient { succeeded, min } => {
                write!(f, "p2p_probe: only {succeeded}/{min} handshakes succeeded")
            }
        }
    }
}

struct Args {
    seeds_path: String,
    min: u64,
    chain: Chain,
    socks5: Option<SocketAddr>,
    timeout: Duration,
}

fn parse_args() -> Result<Args, ProbeError> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0usize;
    let mut seeds_path: Option<String> = None;
    let mut min: u64 = 3;
    let mut chain: Chain = Chain::Mainnet;
    let mut socks5: Option<SocketAddr> = None;
    let mut timeout: Duration = Duration::from_secs(10);

    while i < args.len() {
        let flag = args[i].as_str();
        i += 1;
        // Take the value following `flag`.
        let mut value = |flag: &str| -> Result<String, ProbeError> {
            let value = args
                .get(i)
                .cloned()
                .ok_or_else(|| ProbeError::Usage(format!("{flag} needs a value")))?;
            i += 1;
            Ok(value)
        };
        match flag {
            "--seeds" => seeds_path = Some(value("--seeds")?),
            "--min" => {
                let raw = value("--min")?;
                min = raw
                    .parse()
                    .map_err(|_| ProbeError::Usage(format!("`{raw}` is not a number (--min)")))?;
            }
            "--chain" => {
                let raw = value("--chain")?;
                chain = match raw.as_str() {
                    "mainnet" => Chain::Mainnet,
                    "regtest" => Chain::Regtest,
                    other => {
                        return Err(ProbeError::Usage(format!(
                            "unknown chain `{other}` (mainnet|regtest)"
                        )));
                    }
                };
            }
            "--socks5" => {
                let raw = value("--socks5")?;
                socks5 = Some(parse_endpoint(&raw)?);
            }
            "--timeout-ms" => {
                let raw = value("--timeout-ms")?;
                let ms: u64 = raw.parse().map_err(|_| {
                    ProbeError::Usage(format!("`{raw}` is not a number (--timeout-ms)"))
                })?;
                timeout = Duration::from_millis(ms);
            }
            other => return Err(ProbeError::Usage(format!("unknown flag `{other}`"))),
        }
    }
    Ok(Args {
        seeds_path: seeds_path
            .ok_or_else(|| ProbeError::Usage("--seeds is required".to_string()))?,
        min,
        chain,
        socks5,
        timeout,
    })
}

/// Parse a `host:port` into an endpoint address (used for `--socks5`).
fn parse_endpoint(raw: &str) -> Result<SocketAddr, ProbeError> {
    raw.parse()
        .map_err(|_| ProbeError::Usage(format!("`{raw}` is not a host:port")))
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
            Some((_h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() => {
                p.parse().map_err(|_| {
                    ProbeError::Usage(format!("port `{p}` out of range in line `{line}`"))
                })?
            }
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

/// Minimal JSON string escaping (no serde_json dependency — the allowlist
/// for this crate is tokio + tokio-socks only).
fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// The /16 group key for a successful peer: first two octets of the peer
/// IP when known (direct TCP), otherwise the seed host itself.
fn sixteen_key(peer_endpoint: Option<SocketAddr>, host: &str) -> String {
    match peer_endpoint.and_then(|a| match a.ip() {
        std::net::IpAddr::V4(v4) => Some(v4),
        std::net::IpAddr::V6(_) => None,
    }) {
        Some(v4) => format!("{:02x}{:02x}", v4.octets()[0], v4.octets()[1]),
        None => host.to_string(),
    }
}

#[tokio::main]
async fn main() -> Result<(), ProbeError> {
    let args = parse_args()?;
    let params = Params::for_chain(args.chain);

    let seeds = load_seeds(&args.seeds_path, params.ports.p2p)?;
    if seeds.is_empty() {
        return Err(ProbeError::Usage(format!(
            "seeds file `{}` contains no peers",
            args.seeds_path
        )));
    }

    let start = Instant::now();

    let mut handles = Vec::new();
    for seed in &seeds {
        let ep = Endpoint::new(seed.host.clone(), seed.port);
        let proxy = args.socks5.map(Proxy::Socks5).unwrap_or(Proxy::None);
        let timeout = args.timeout;
        let cfg = HandshakeConfig::from_params(&params);
        handles.push(tokio::spawn(async move {
            let t0 = Instant::now();
            let result = async {
                let transport = connect(&ep, proxy, timeout).await?;
                let peer_endpoint = transport.peer_endpoint();
                let mut hs = Handshake::new(transport, cfg);
                let info = hs.start(timeout).await?;
                Ok::<_, HandshakeError>((peer_endpoint, info))
            }
            .await;
            let ms = t0.elapsed().as_millis() as u64;
            (result, ms)
        }));
    }

    let mut per_peer: Vec<(String, bool, u64)> = Vec::new();
    let mut groups: BTreeSet<String> = BTreeSet::new();
    let mut succeeded = 0u64;

    for (i, handle) in handles.into_iter().enumerate() {
        let addr = seeds[i].display.clone();
        let (result, ms) = match handle.await {
            Ok(completed) => completed,
            Err(join) => {
                eprintln!("p2p_probe: {addr}: probe task did not finish: {join}");
                (Err(HandshakeError::Cancelled), 0)
            }
        };
        match result {
            Ok((peer_endpoint, _info)) => {
                succeeded += 1;
                per_peer.push((addr.clone(), true, ms));
                groups.insert(sixteen_key(peer_endpoint, &seeds[i].host));
            }
            Err(err) => {
                eprintln!("p2p_probe: {addr}: {err}");
                per_peer.push((addr, false, ms));
            }
        }
    }

    let total_ms = start.elapsed().as_millis() as u64;
    let failed = (seeds.len() as u64) - succeeded;

    let mut out = String::new();
    out.push_str("{\n");
    out.push_str(&format!("  \"total\": {},\n", seeds.len()));
    out.push_str(&format!("  \"succeeded\": {},\n", succeeded));
    out.push_str(&format!("  \"failed\": {},\n", failed));
    out.push_str(&format!("  \"time_ms\": {},\n", total_ms));
    out.push_str("  \"per_peer\": [\n");
    for (i, (addr, ok, ms)) in per_peer.iter().enumerate() {
        let comma = if i + 1 == per_peer.len() { "" } else { "," };
        out.push_str(&format!(
            "    {{ \"addr\": \"{}\", \"ok\": {}, \"ms\": {} }}{}\n",
            json_escape(addr),
            ok,
            ms,
            comma
        ));
    }
    out.push_str("  ],\n");
    out.push_str(&format!("  \"sixteen_groups\": {}\n", groups.len()));
    out.push_str("}\n");
    print!("{out}");

    if succeeded >= args.min {
        Ok(())
    } else {
        Err(ProbeError::Insufficient {
            succeeded,
            min: args.min,
        })
    }
}
