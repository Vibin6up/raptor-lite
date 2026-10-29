#![forbid(unsafe_code)]
//! Curated seed list generator (PLAN §3.14) — dispatched by
//! `cargo xtask gen-seeds`.
//!
//! Fetches, dedupes, and persists `crates/rl-p2p/seeds/mainnet.json` from
//! three sources, in priority order:
//!
//! 1. **`progress_md`** — the peers handshake-verified on mainnet port
//!    10226, listed in `docs/PROGRESS.md` ("Peers (port 10226,
//!    handshake-verified)" entry; backticked IPv4 literals only).
//! 2. **`rpc_getpeerinfo`** — ONE `getpeerinfo` RPC call against the local
//!    Core node; outbound peers connected on :10226. Cookie auth; the
//!    cookie is read from `--cookie` / `$RL_RPC_COOKIE` and never printed.
//! 3. **`dns`** — the spec-01 DNS seeds (`lbdn.raptoreum.com`,
//!    `51.89.21.112`), enumerated: each name's resolved IPv4 addresses plus
//!    the hostname itself (DNS may change later; the wallet resolves at
//!    connect time).
//!
//! Output: deduped (by host:port), sorted (IPv4 numeric, then hostnames),
//! written with per-source counts. The file is committed; binaries embed
//! it via `rl_p2p::peer::seeds::EMBEDDED_MAINNET`.
//!
//! Flags (all optional):
//! - `--out PATH`       default `crates/rl-p2p/seeds/mainnet.json`
//! - `--progress PATH`  default `docs/PROGRESS.md`
//! - `--rpc-url URL`    default `http://127.0.0.1:18776/` (the local
//!   P0-04 mainnet node's `-rpcport`)
//! - `--cookie PATH`    default `$HOME/.cache/raptor-lite/p0-04-node/.cookie`
//!   (env `$RL_RPC_COOKIE` wins)

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{SystemTime, UNIX_EPOCH};

use rl_p2p::peer::seeds::DNS_SEEDS;

const MAINNET_PORT: u16 = 10226;
const PROGRESS_MARKER: &str = "- **Peers (port 10226";

struct Opts {
    out: String,
    progress: String,
    rpc_url: String,
    cookie: Option<String>,
}

fn parse_args() -> Result<Opts, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut o = Opts {
        out: "crates/rl-p2p/seeds/mainnet.json".into(),
        progress: "docs/PROGRESS.md".into(),
        rpc_url: "http://127.0.0.1:18776/".into(),
        cookie: None,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" => {
                i += 1;
                o.out = args.get(i).cloned().unwrap_or_default();
            }
            "--progress" => {
                i += 1;
                o.progress = args.get(i).cloned().unwrap_or_default();
            }
            "--rpc-url" => {
                i += 1;
                o.rpc_url = args.get(i).cloned().unwrap_or_default();
            }
            "--cookie" => {
                i += 1;
                o.cookie = Some(args.get(i).cloned().unwrap_or_default());
            }
            other => {
                eprintln!("gen_seeds: unknown argument `{other}`");
                return Err(format!("unknown argument `{other}`"));
            }
        }
        i += 1;
    }
    if o.cookie.is_none() {
        o.cookie = std::env::var("RL_RPC_COOKIE").ok();
    }
    if o.cookie.is_none() {
        let home = std::env::var("HOME");
        if let Ok(home) = home {
            let p = format!("{home}/.cache/raptor-lite/p0-04-node/.cookie");
            o.cookie = std::path::Path::new(&p).exists().then_some(p);
        }
    }
    Ok(o)
}

/// Backticked IPv4 literals from the PROGRESS.md handshake-verified peer
/// entry (and its continuation lines).
fn parse_progress_peers(md: &str) -> Vec<(String, u16)> {
    let mut out = Vec::new();
    let mut in_block = false;
    for line in md.lines() {
        if !in_block {
            if line.trim_start().starts_with(PROGRESS_MARKER) {
                in_block = true;
            } else {
                continue;
            }
        } else if line.trim().is_empty() || line.starts_with('-') || line.starts_with('#') {
            break;
        }
        // Inline code segments are the odd-indexed runs of the split.
        let parts: Vec<&str> = line.split('`').collect();
        for i in (1..parts.len()).step_by(2) {
            if let Ok(ip) = parts[i].trim().parse::<Ipv4Addr>() {
                // Handshake-verified per PROGRESS.md — trust the list.
                out.push((ip.to_string(), MAINNET_PORT));
            }
        }
    }
    out
}

/// One `getpeerinfo` RPC call; returns outbound :10226 peers.
fn rpc_getpeerinfo(url: &str, cookie: &str) -> Result<Vec<(String, u16)>, String> {
    let auth =
        std::fs::read_to_string(cookie).map_err(|e| format!("reading cookie `{cookie}`: {e}"))?;
    let body = r#"{"jsonrpc":"1.0","id":"gen-seeds","method":"getpeerinfo"}"#;
    let resp = http_post_json(url, body, &auth)?;
    let v: serde_json::Value =
        serde_json::from_str(&resp).map_err(|e| format!("RPC reply: {e}"))?;
    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
        return Err(format!("RPC error: {err}"));
    }
    let peers = v["result"]
        .as_array()
        .ok_or_else(|| "getpeerinfo: no result array".to_string())?;
    let mut out = Vec::new();
    for p in peers {
        // Inbound peers can't be connected to outbound.
        if p.get("inbound").and_then(|b| b.as_bool()).unwrap_or(false) {
            continue;
        }
        let addr = p.get("addr").and_then(|a| a.as_str()).unwrap_or("");
        let Some((host, port)) = addr.rsplit_once(':') else {
            continue;
        };
        let port: u16 = match port.parse() {
            Ok(p) => p,
            Err(_) => continue,
        };
        if port != MAINNET_PORT {
            continue;
        }
        if host.parse::<Ipv4Addr>().is_ok() {
            out.push((host.to_string(), port));
        }
    }
    Ok(out)
}

/// Minimal HTTP/1.1 POST (Connection: close); returns the body.
fn http_post_json(url: &str, body: &str, auth_userpass: &str) -> Result<String, String> {
    let without_scheme = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("only http:// URLs supported: {url}"))?;
    let (host_port, path) = match without_scheme.split_once('/') {
        Some((h, p)) => (h, format!("/{p}")),
        None => (without_scheme, "/".to_string()),
    };
    let addr: SocketAddr = host_port
        .parse()
        .map_err(|e| format!("bad RPC URL host `{host_port}`: {e}"))?;
    let mut conn = TcpStream::connect(addr).map_err(|e| format!("connecting {addr}: {e}"))?;
    let _ = conn.set_read_timeout(Some(std::time::Duration::from_secs(10)));
    use std::io::{Read, Write};
    let b64 = base64(auth_userpass.trim().as_bytes());
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nAuthorization: Basic {b64}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    conn.write_all(req.as_bytes())
        .map_err(|e| format!("writing request: {e}"))?;
    let mut raw = Vec::new();
    conn.read_to_end(&mut raw)
        .map_err(|e| format!("reading reply: {e}"))?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let head_end = text
        .find("\r\n\r\n")
        .ok_or_else(|| "no HTTP head in reply".to_string())?;
    let status = text
        .get(..head_end)
        .and_then(|h| h.lines().next())
        .unwrap_or("");
    if !status.starts_with("HTTP/1.1 200") {
        return Err(format!("non-200 status: {status}"));
    }
    Ok(text[head_end + 4..].to_string())
}

fn base64(input: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Enumerate the spec-01 DNS seeds: resolved IPv4 records + the hostname.
fn enumerate_dns() -> Vec<(String, u16)> {
    let mut out = Vec::new();
    for name in DNS_SEEDS {
        match (name.to_string(), MAINNET_PORT).to_socket_addrs() {
            Ok(addrs) => {
                for a in addrs {
                    if let std::net::IpAddr::V4(ip) = a.ip() {
                        out.push((ip.to_string(), MAINNET_PORT));
                    }
                }
                out.push((name.to_string(), MAINNET_PORT));
            }
            Err(e) => {
                eprintln!(
                    "gen_seeds: warning: DNS seed `{name}` unresolvable ({e}); keeping hostname only"
                );
                out.push((name.to_string(), MAINNET_PORT));
            }
        }
    }
    out
}

fn iso8601_utc(secs: u64) -> String {
    let days = secs / 86400;
    let rem = secs % 86400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Hinnant's civil_from_days.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if mo <= 2 { y + 1 } else { y };
    format!("{year:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

type Source = &'static str;

fn sort_key(entry: &(String, u16)) -> (u8, [u8; 4], String) {
    match entry.0.parse::<Ipv4Addr>() {
        Ok(ip) => (0, ip.octets(), String::new()),
        Err(_) => (1, [0; 4], entry.0.clone()),
    }
}

fn main() -> Result<(), String> {
    let opts = parse_args()?;
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    // Source 1: PROGRESS.md handshake-verified peers.
    let progress_entries: Vec<(Source, (String, u16))> =
        match std::fs::read_to_string(&opts.progress) {
            Ok(md) => parse_progress_peers(&md)
                .into_iter()
                .map(|e| ("progress_md", e))
                .collect(),
            Err(e) => {
                eprintln!("gen_seeds: warning: cannot read `{}`: {e}", opts.progress);
                Vec::new()
            }
        };

    // Source 2: one getpeerinfo call against the local Core node.
    let rpc_entries: Vec<(Source, (String, u16))> = match &opts.cookie {
        Some(cookie) => match rpc_getpeerinfo(&opts.rpc_url, cookie) {
            Ok(entries) => entries
                .into_iter()
                .map(|e| ("rpc_getpeerinfo", e))
                .collect(),
            Err(e) => {
                eprintln!(
                    "gen_seeds: warning: getpeerinfo failed: {e} (continuing without RPC source)"
                );
                Vec::new()
            }
        },
        None => {
            eprintln!("gen_seeds: warning: no RPC cookie found (continuing without RPC source)");
            Vec::new()
        }
    };

    // Source 3: DNS seeds, enumerated.
    let dns_entries: Vec<(Source, (String, u16))> =
        enumerate_dns().into_iter().map(|e| ("dns", e)).collect();

    // Dedupe by host:port; first (highest-priority) source wins.
    let mut deduped: BTreeMap<(String, u16), Source> = BTreeMap::new();
    let mut source_counts: BTreeMap<String, u64> = BTreeMap::new();
    for (source, entry) in progress_entries
        .into_iter()
        .chain(rpc_entries)
        .chain(dns_entries)
    {
        *source_counts.entry(source.to_string()).or_insert(0) += 1;
        deduped.entry(entry).or_insert(source);
    }

    let mut seeds: Vec<(String, u16)> = deduped.keys().cloned().collect();
    seeds.sort_by_key(sort_key);
    if seeds.is_empty() {
        return Err("gen_seeds: no seeds from any source; refusing to write an empty file".into());
    }

    let seed_entries: Vec<rl_p2p::peer::seeds::SeedEntry> = seeds
        .iter()
        .map(|(host, port)| rl_p2p::peer::seeds::SeedEntry {
            host: host.clone(),
            port: *port,
        })
        .collect();
    let file = rl_p2p::peer::seeds::SeedFile {
        chain: "mainnet".into(),
        port: MAINNET_PORT,
        generated_at: iso8601_utc(now_secs),
        sources: source_counts.clone(),
        seeds: seed_entries,
    };

    let json =
        serde_json::to_string_pretty(&file).map_err(|e| format!("seed file serializes: {e}"))?;
    match std::path::Path::new(&opts.out).parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            std::fs::create_dir_all(parent).map_err(|e| format!("seed dir created: {e}"))?;
        }
        _ => {}
    }
    std::fs::write(&opts.out, format!("{json}\n"))
        .map_err(|e| format!("seed file written: {e}"))?;

    // Summary (hosts only — never the cookie).
    let mut by_source: BTreeMap<Source, BTreeSet<(String, u16)>> = BTreeMap::new();
    for (host, port) in deduped.keys() {
        let source = deduped[&(host.clone(), *port)];
        by_source
            .entry(source)
            .or_default()
            .insert((host.clone(), *port));
    }
    for source in ["progress_md", "rpc_getpeerinfo", "dns"] {
        let n = by_source.get(source).map(|s| s.len()).unwrap_or(0);
        println!(
            "gen_seeds: {source}: {n} unique (of {} fetched)",
            source_counts.get(source).copied().unwrap_or(0)
        );
    }
    println!(
        "gen_seeds: wrote {} seeds (deduped, sorted) to {}",
        deduped.len(),
        opts.out
    );
    Ok(())
}
