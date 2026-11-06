#![forbid(unsafe_code)]
//! Curated seed list generator (PLAN §3.14) — dispatched by
//! `cargo xtask gen-seeds`.
//!
//! Fetches candidate peers from three sources, in priority order:
//!
//! 1. **`progress_md`** — the peers handshake-verified on mainnet port
//!    10226, listed in `docs/PROGRESS.md` (the "Peers (port 10226,
//!    handshake-verified)" entry; backticked IPv4 literals only).
//! 2. **`rpc_getpeerinfo`** — ONE `getpeerinfo` RPC call against the local
//!    Core node (read-only); outbound peers connected on :10226, each with
//!    its `conntime` (connection start, unix seconds). Cookie auth; the
//!    cookie is read from `--cookie` / `$RL_RPC_COOKIE` and never printed.
//! 3. **`dns`** — the spec-01 DNS seeds (`lbdn.raptoreum.com`,
//!    `51.89.21.112`), enumerated: each name's resolved IPv4 addresses plus
//!    the hostname itself (DNS may change later; the wallet resolves at
//!    connect time).
//!
//! **Verification (P4-A2-2):** unless `--no-probe`, every candidate is
//! handshake-verified against mainnet before it may enter the list:
//!
//! * TCP connect to `host:10226` (8 s default, `--probe-timeout`).
//! * Send a `version` message built **byte-identically** to the production
//!   handshake ([`rl_p2p::peer::handshake::Handshake`]: `version_payload`
//!   with `services 0`, all-zero `addrMe`, `addrFrom` = the peer endpoint,
//!   nonce, `raptor-lite/<version>`, height 0, relay off, non-smartnode) —
//!   malformed versions earn a 120-minute IP ban on RTM nodes, so the
//!   probe reuses the exact wire bytes production sends.
//! * Accept the peer only if its `version` reply has the mainnet magic,
//!   protocol version ≥ [`MIN_PROTOCOL_VERSION`], and service bits
//!   advertising NODE_BLOOM (a light client must be able to `filterload`
//!   against the peer).
//! * The final list is ordered by uptime from `getpeerinfo` (`conntime`
//!   ascending — longest-connected peer first); candidates without a known
//!   `conntime` follow in IP order. At most **2 peers per /16** and at
//!   least **6 /16s** must remain; otherwise the file is refused (an
//!   unverified or single-subnet list would not survive a network outage).
//!
//! Output: the kept seeds, with per-source counts and the generation
//! timestamp, written to `crates/rl-p2p/seeds/mainnet.json`. The file is
//! committed; binaries embed it via `rl_p2p::peer::seeds::EMBEDDED_MAINNET`.
//!
//! Flags (all optional):
//! - `--out PATH`       default `crates/rl-p2p/seeds/mainnet.json`
//! - `--progress PATH`  default `docs/PROGRESS.md`
//! - `--rpc-url URL`    default `http://127.0.0.1:18776/` (the local
//!   P0-04 mainnet node's `-rpcport`)
//! - `--cookie PATH`    default `$HOME/.cache/raptor-lite/p0-04-node/.cookie`
//!   (env `$RL_RPC_COOKIE` wins)
//! - `--no-probe`       legacy behaviour: skip the handshake verification,
//!   dedupe and sort all candidates (IPv4 numeric, then hostnames). For
//!   offline/dev use — the committed file must come from a verified run.
//! - `--probe-timeout S` per-peer probe timeout in seconds (default 8).

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rl_p2p::cmd::{Command, names};
use rl_p2p::framing::{Frame, HEADER_SIZE, MAX_PAYLOAD};
use rl_p2p::peer::handshake::{
    MIN_PROTOCOL_VERSION, PROTOCOL_VERSION, decode_version, mn_auth_challenge, new_nonce,
    version_payload,
};
use rl_p2p::peer::seeds::DNS_SEEDS;
use rl_p2p::session::{Address, CService};
use rl_primitives::network::Params;

const MAINNET_PORT: u16 = 10226;
const PROGRESS_MARKER: &str = "- **Peers (port 10226";
/// `NODE_BLOOM` (Core `protocol.h:298`: `(1 << 2)`): a light client
/// requires the peer to accept `filterload`/`filteradd`.
const NODE_BLOOM: u64 = 0x0004;
/// Max seeds kept per /16 (subnet diversity, cf. PeerManager's own rule).
const MAX_PER_SLASH16: usize = 2;
/// Minimum distinct /16s the kept list must span.
const MIN_SLASH16S: usize = 6;

/// One candidate seed: a host (IP literal or hostname) plus, when the
/// candidate came from `getpeerinfo`, the peer's `conntime` (connection
/// start, unix seconds) for uptime ordering.
#[derive(Clone, Debug)]
struct Cand {
    host: String,
    port: u16,
    conntime: Option<u64>,
}

impl Cand {
    fn key(&self) -> (String, u16) {
        (self.host.clone(), self.port)
    }
}

struct Opts {
    out: String,
    progress: String,
    rpc_url: String,
    cookie: Option<String>,
    no_probe: bool,
    probe_timeout: Duration,
}

fn parse_args() -> Result<Opts, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut o = Opts {
        out: "crates/rl-p2p/seeds/mainnet.json".into(),
        progress: "docs/PROGRESS.md".into(),
        rpc_url: "http://127.0.0.1:18776/".into(),
        cookie: None,
        no_probe: false,
        probe_timeout: Duration::from_secs(8),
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
            "--no-probe" => {
                o.no_probe = true;
            }
            "--probe-timeout" => {
                i += 1;
                let raw = args.get(i).map(String::as_str).unwrap_or("?");
                let s: u64 = args
                    .get(i)
                    .and_then(|v| v.parse().ok())
                    .filter(|&v: &u64| (1..=300).contains(&v))
                    .ok_or_else(|| format!("--probe-timeout takes 1..=300 seconds, got `{raw}`"))?;
                o.probe_timeout = Duration::from_secs(s);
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
fn parse_progress_peers(md: &str) -> Vec<Cand> {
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
                out.push(Cand {
                    host: ip.to_string(),
                    port: MAINNET_PORT,
                    conntime: None,
                });
            }
        }
    }
    out
}

/// One `getpeerinfo` RPC call; returns outbound :10226 peers with their
/// `conntime` (unix seconds — connection start; smaller = longer uptime).
fn rpc_getpeerinfo(url: &str, cookie: &str) -> Result<Vec<Cand>, String> {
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
            out.push(Cand {
                host: host.to_string(),
                port,
                conntime: p.get("conntime").and_then(|c| c.as_u64()),
            });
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
fn enumerate_dns() -> Vec<Cand> {
    let mut out = Vec::new();
    for name in DNS_SEEDS {
        match (name.to_string(), MAINNET_PORT).to_socket_addrs() {
            Ok(addrs) => {
                for a in addrs {
                    if let IpAddr::V4(ip) = a.ip() {
                        out.push(Cand {
                            host: ip.to_string(),
                            port: MAINNET_PORT,
                            conntime: None,
                        });
                    }
                }
                out.push(Cand {
                    host: name.to_string(),
                    port: MAINNET_PORT,
                    conntime: None,
                });
            }
            Err(e) => {
                eprintln!(
                    "gen_seeds: warning: DNS seed `{name}` unresolvable ({e}); keeping hostname only"
                );
                out.push(Cand {
                    host: name.to_string(),
                    port: MAINNET_PORT,
                    conntime: None,
                });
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

fn sort_key(host: &str) -> (u8, [u8; 4], String) {
    match host.parse::<Ipv4Addr>() {
        Ok(ip) => (0, ip.octets(), String::new()),
        Err(_) => (1, [0; 4], host.to_string()),
    }
}

/// Final ordering: known-uptime peers first (`conntime` ascending — the
/// longest-connected peer is the most established), then unknown-uptime
/// peers in IP order.
fn final_order(c: &Cand) -> (u8, u64, (u8, [u8; 4], String)) {
    match c.conntime {
        Some(ct) => (0, ct, sort_key(&c.host)),
        None => (1, 0, sort_key(&c.host)),
    }
}

/// /16 diversity group: an IPv4 literal's first two octets; a hostname is
/// its own group (at most two entries per hostname anyway).
fn slash16(host: &str) -> (bool, u32, String) {
    match host.parse::<Ipv4Addr>() {
        Ok(ip) => {
            let o = ip.octets();
            (true, (o[0] as u32) << 8 | o[1] as u32, String::new())
        }
        Err(_) => (false, 0, host.to_string()),
    }
}

/// Unix seconds now (Core uses `time(nullptr)` in the `version` field).
fn unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The peer-endpoint address for the `addrFrom` slot, byte-identical to
/// the production handshake's `addr_from_service`: the peer IP mapped into
/// the 16-byte slot (`::ffff:a.b.c.d`), services 0, port 0.
fn addr_from(peer: SocketAddr) -> Address {
    let mut ip = [0u8; 16];
    if let IpAddr::V4(v4) = peer.ip() {
        ip[10] = 0xff;
        ip[11] = 0xff;
        ip[12..].copy_from_slice(&v4.octets());
    }
    Address {
        timestamp: unix_secs() as u32,
        services: 0,
        service: CService { ip, port: 0 },
    }
}

/// Handshake-verify ONE endpoint: connect, send our `version` (built
/// byte-identically to [`rl_p2p::peer::handshake::Handshake`]), read the
/// peer's `version`, require the mainnet magic, protocol version ≥
/// [`MIN_PROTOCOL_VERSION`] and NODE_BLOOM advertised, send `verack`,
/// close. Returns the peer's service bits on success.
fn probe_addr(addr: SocketAddr, timeout: Duration) -> Result<u64, String> {
    use std::io::{Read, Write};
    let mut conn =
        TcpStream::connect_timeout(&addr, timeout).map_err(|e| format!("connect {addr}: {e}"))?;
    let _ = conn.set_read_timeout(Some(timeout));
    let _ = conn.set_write_timeout(Some(timeout));

    // Exact production values (HandshakeConfig::new defaults).
    let magic = Params::MAINNET.magic;
    let nonce = new_nonce();
    let ts = unix_secs();
    let user_agent = format!("raptor-lite/{}", env!("CARGO_PKG_VERSION"));
    let payload = version_payload(
        PROTOCOL_VERSION,
        0, // services: a light client offers none
        ts,
        &Address::default(), // addrMe: all-zero, as production sends
        &addr_from(addr),
        nonce,
        &user_agent,
        0,     // starting_height
        false, // relay
        &mn_auth_challenge(nonce, ts, &user_agent),
        false, // smartnode_connection
    );
    let cmd = Command::new(names::VERSION).map_err(|e| format!("version command: {e}"))?;
    let frame = Frame::new(magic, cmd, payload).map_err(|e| format!("version frame: {e}"))?;
    conn.write_all(&frame.encode())
        .map_err(|e| format!("writing version to {addr}: {e}"))?;

    // Read exactly one reply frame (24-byte header, then the declared
    // payload) and validate it the way the production handshake does.
    let mut header = [0u8; HEADER_SIZE];
    conn.read_exact(&mut header)
        .map_err(|e| format!("reading reply header from {addr}: {e}"))?;
    let len = u32::from_le_bytes([header[16], header[17], header[18], header[19]]);
    if len > MAX_PAYLOAD {
        return Err(format!(
            "{addr}: reply payload {len}B exceeds max {MAX_PAYLOAD}"
        ));
    }
    let len = len as usize;
    let mut full = Vec::with_capacity(HEADER_SIZE + len);
    full.extend_from_slice(&header);
    full.resize(full.len() + len, 0);
    conn.read_exact(&mut full[HEADER_SIZE..])
        .map_err(|e| format!("reading reply payload from {addr}: {e}"))?;
    let reply = Frame::decode(&full).map_err(|e| format!("decoding reply from {addr}: {e}"))?;
    if reply.magic != magic {
        let got = reply.magic;
        return Err(format!(
            "{addr}: wrong magic {got:x?} (not the mainnet network)"
        ));
    }
    if reply.command.as_str() != names::VERSION {
        return Err(format!(
            "{addr}: first message is `{}`, expected version",
            reply.command.as_str()
        ));
    }
    let info =
        decode_version(&reply.payload).map_err(|e| format!("{addr}: version fields: {e}"))?;
    if info.version < MIN_PROTOCOL_VERSION {
        return Err(format!(
            "{addr}: protocol version {} below minimum {MIN_PROTOCOL_VERSION}",
            info.version
        ));
    }
    if info.services & NODE_BLOOM == 0 {
        return Err(format!(
            "{addr}: services {:#010x} do not advertise NODE_BLOOM",
            info.services
        ));
    }
    let verack_cmd = Command::new(names::VERACK).map_err(|e| format!("verack command: {e}"))?;
    let verack =
        Frame::new(magic, verack_cmd, Vec::new()).map_err(|e| format!("verack frame: {e}"))?;
    let _ = conn.write_all(&verack.encode()); // fire-and-forget, as Handshake::start
    Ok(info.services)
}

/// Handshake-verify a candidate host: IP literal directly, hostname via its
/// resolved IPv4 addresses (any one answering is enough; the seed keeps the
/// hostname, the wallet resolves at connect time).
fn probe_peer(c: &Cand, timeout: Duration) -> Result<u64, String> {
    let addrs: Vec<SocketAddr> = match c.host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, c.port)],
        Err(_) => (c.host.as_str(), c.port)
            .to_socket_addrs()
            .map_err(|e| format!("resolve {}: {e}", c.host))?
            .filter(|a| a.is_ipv4())
            .collect(),
    };
    if addrs.is_empty() {
        return Err(format!("{}: no IPv4 address", c.host));
    }
    let mut last = format!("{}: no address probed", c.host);
    for a in addrs {
        match probe_addr(a, timeout) {
            Ok(services) => return Ok(services),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn main() -> Result<(), String> {
    let opts = parse_args()?;
    let now_secs = unix_secs() as u64;

    // Source 1: PROGRESS.md handshake-verified peers.
    let progress_entries: Vec<(Source, Cand)> = match std::fs::read_to_string(&opts.progress) {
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
    let rpc_entries: Vec<(Source, Cand)> = match &opts.cookie {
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
    let dns_entries: Vec<(Source, Cand)> =
        enumerate_dns().into_iter().map(|e| ("dns", e)).collect();

    // Dedupe by host:port; first (highest-priority) source wins.
    let mut deduped: BTreeMap<(String, u16), (Source, Cand)> = BTreeMap::new();
    let mut source_counts: BTreeMap<String, u64> = BTreeMap::new();
    for (source, cand) in progress_entries
        .into_iter()
        .chain(rpc_entries)
        .chain(dns_entries)
    {
        *source_counts.entry(source.to_string()).or_insert(0) += 1;
        deduped.entry(cand.key()).or_insert_with(|| (source, cand));
    }

    if deduped.is_empty() {
        return Err(
            "gen_seeds: no candidates from any source; refusing to write an empty file".into(),
        );
    }

    let candidates: Vec<Cand> = deduped.values().map(|(_, c)| c.clone()).collect();

    // Verify: handshake every candidate (default) or keep all (legacy).
    let mut kept: Vec<Cand> = Vec::new();
    if opts.no_probe {
        eprintln!("gen_seeds: --no-probe: skipping handshake verification (dev mode)");
        kept = candidates;
    } else {
        // Probe order: longest-uptime peer first — if the wire bytes were
        // somehow wrong, the first (most-established) peer shows it before
        // any batch of dials goes out.
        let mut order = candidates.clone();
        order.sort_by_key(final_order);
        for (i, c) in order.iter().enumerate() {
            if i > 0 {
                std::thread::sleep(Duration::from_secs(1));
            }
            match probe_peer(c, opts.probe_timeout) {
                Ok(services) => {
                    let uptime = c
                        .conntime
                        .map(|ct| format!("~{}h up", (now_secs.saturating_sub(ct)) / 3600));
                    eprintln!(
                        "gen_seeds: probe {}: ok (services {services:#010x}, {})",
                        c.host,
                        uptime.unwrap_or_else(|| "no conntime".into())
                    );
                    kept.push(c.clone());
                }
                Err(why) => {
                    eprintln!("gen_seeds: probe {}: dropped — {why}", c.host);
                }
            }
        }
    }

    // Uptime order (known-uptime first, conntime ascending), then IP order.
    kept.sort_by_key(final_order);

    // /16 diversity: at most MAX_PER_SLASH16 per group, keeping the
    // highest-ranked (longest-uptime) peers.
    let mut per16: BTreeMap<(bool, u32, String), usize> = BTreeMap::new();
    let mut seeds: Vec<Cand> = Vec::new();
    for c in kept {
        let g = slash16(&c.host);
        let n = per16.entry(g.clone()).or_insert(0);
        if *n < MAX_PER_SLASH16 {
            *n += 1;
            seeds.push(c);
        }
    }

    let groups: BTreeSet<(bool, u32, String)> = seeds.iter().map(|c| slash16(&c.host)).collect();
    if groups.len() < MIN_SLASH16S {
        return Err(format!(
            "gen_seeds: only {} /16s remain after verification/capping (need ≥ {MIN_SLASH16S}); refusing to write",
            groups.len()
        ));
    }

    let seed_entries: Vec<rl_p2p::peer::seeds::SeedEntry> = seeds
        .iter()
        .map(|c| rl_p2p::peer::seeds::SeedEntry {
            host: c.host.clone(),
            port: c.port,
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
        let (source, _) = &deduped[&(host.clone(), *port)];
        by_source
            .entry(*source)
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
    let mode = if opts.no_probe {
        "none (--no-probe)"
    } else {
        "handshake + NODE_BLOOM"
    };
    println!(
        "gen_seeds: kept {} seeds ({} /16s, uptime-ordered, {mode} verification)",
        seeds.len(),
        groups.len()
    );
    println!("gen_seeds: wrote {} seeds to {}", seeds.len(), opts.out);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `iso8601_utc` must match the UTC calendar exactly (Hinnant's
    /// civil_from_days); a single wrong divisor yields a plausible-looking
    /// but invalid date (P4-A2-2 caught a `day` that read "243").
    #[test]
    fn iso8601_known_values() {
        assert_eq!(iso8601_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601_utc(1614369600), "2021-02-26T20:00:00Z");
        assert_eq!(iso8601_utc(1793901497), "2026-11-05T17:58:17Z");
        assert_eq!(iso8601_utc(1793928590), "2026-11-06T01:29:50Z");
    }

    /// The day-of-month in a generated stamp is always 1..=31.
    #[test]
    fn iso8601_day_range() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let s = iso8601_utc(now);
        let day: u32 = s[8..10].parse().expect("two-digit day");
        assert!((1..=31).contains(&day), "day out of range in `{s}`");
    }
}
