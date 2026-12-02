//! badnet — a scan rehearsal over a bad network, checked against Electrum.
//!
//! Release tool: before shipping, scan a mainnet range through mainnet peers
//! whose traffic is degraded by loopback proxies (slow, dead, refusing,
//! dropping, muting) and check that no payment to a set of watched public
//! addresses is missing. A pinned-TLS Electrum server supplies the truth.
//! It never touches a wallet or a key: it watches public addresses only, and
//! never reads anything under `~/.config`.
//!
//! Usage:
//!
//! ```text
//! badnet --data-dir DIR --blocks 60000 --mode MIX --peers host:port,...
//!         [--restart-at PERCENT] [--seed N]
//! ```
//!
//! `--mode` is a comma list with one word per peer: `good` (passes bytes
//! both ways), `slow` (peer-to-wallet bytes at 24 KB/s), `dead` (accepts,
//! never answers, never closes), `refuse` (no listener, so the connect
//! fails), `drop` (good for 8 s of each connection, then closes it; new
//! connects are refused for 20 s, then accepted again), `mute` (good until
//! 300 KB went to the wallet on that connection, then swallows everything
//! and stays open). Each proxy listens on its own loopback address
//! (`127.(n+1).0.1:10226`, n = the peer's index) so every proxy sits in its
//! own /16 and can use the mainnet port.
//!
//! With `--peers` omitted, the embedded mainnet seed list is probed and the
//! first four that answer (shuffled by `--seed`) are used.
//!
//! `--restart-at P` drops the `LiveNet` once at P percent of the range
//! (mid session) and continues with a fresh one from the last returned
//! `scanned + 1`.
//!
//! A truth transaction that pays no watched address and spends no watched
//! coin received inside the range (a sweep of older coins) is listed apart: a
//! scan of the range alone can't know those coins.
//!
//! Exit 0 with `RESULT: OK` only if both missing counts are 0; otherwise
//! `RESULT: MISSING n` with up to 20 txids, exit 1. A missing payment is a
//! result, not a bug of this tool.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::env;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};

use rl_core::CURATED_ELECTRUM_SERVERS;
use rl_primitives::block::{Block, BlockHash, BlockHeader, verify_full_block};
use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};
use rl_primitives::hash::Hash160;
use rl_primitives::network::{Chain, Params};
use rl_primitives::script::Script;
use rl_primitives::tx::{OutPoint, RawTx, Txid};
use rl_spv::bloom::policy::{MIN_SCAN_PEERS, WatchSet};
use rl_spv::live::{LiveError, LiveNet};
use rl_spv::peers::Endpoint;
use rl_spv::scan::scanner::{MAX_SCAN_PEERS, ScanEvent};
use rl_spv::sync::TcpSegmentFetcher;

/// A small deterministic RNG (splitmix64) for shuffling the seed list.
#[derive(Clone, Copy)]
struct Rng(u64);

impl Rng {
    /// Create the RNG from a seed.
    #[must_use]
    const fn new(seed: u64) -> Self {
        Self(seed)
    }
    /// The next 64 bits.
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// Fisher–Yates shuffle with `rng`.
fn shuffle<T>(v: &mut [T], rng: &mut Rng) {
    for i in (1..v.len()).rev() {
        let j = (rng.next_u64() % (i as u64 + 1)) as usize;
        v.swap(i, j);
    }
}

/// The mainnet P2P port (LiveNet rejects any other for mainnet endpoints).
const MAINNET_P2P_PORT: u16 = 10226;
/// `slow` mode: peer-to-wallet byte rate, 24 KB/s.
const SLOW_RATE_BPS: u64 = 24 * 1024;
/// `slow` mode: the piece size slept between, 4 KB.
const SLOW_CHUNK: usize = 4 * 1024;
/// `drop` mode: good for this long on each connection.
const DROP_GOOD: Duration = Duration::from_secs(8);
/// `drop` mode: after the close, new connects are refused for this long.
const DROP_REFUSE: Duration = Duration::from_secs(20);
/// `mute` mode: swallow everything once this much went to the wallet.
const MUTE_AFTER: u64 = 300 * 1024;
/// A `scan_batch` error is retried from `scanned + 1` up to this many times.
const MAX_RETRIES: u32 = 20;
/// The pause between retries, as the app does.
const RETRY_DELAY: Duration = Duration::from_secs(2);
/// Re-asks of a `done` scan that found withheld payments, capped.
const MAX_REASKS: u32 = 3;
/// Full blocks fetched for the watch-set build, spread over the range.
const SAMPLE_BLOCKS: usize = 40;
/// At most this many addresses are kept for the scan.
const MAX_ADDRESSES: usize = 30;
/// A kept address needs at least this many history entries.
const MIN_HIST: usize = 20;
/// ... and at most this many.
const MAX_HIST: usize = 3_000;
/// The embedded mainnet seed list (rl-p2p's data, port 10226).
const EMBEDDED_SEEDS: &str = include_str!("../../rl-p2p/seeds/mainnet.json");

// ---------------------------------------------------------------------------
// Arguments

/// Parsed command line.
#[derive(Debug)]
struct Args {
    /// Header-store directory (a fresh subdir is created inside; never a wallet).
    data_dir: PathBuf,
    /// Range width: `[tip - blocks, tip - 6]`.
    blocks: u64,
    /// One mode word per peer, comma separated.
    mode: String,
    /// Comma list of `host:port` mainnet peers (empty = discover from seeds).
    peers: String,
    /// Drop the `LiveNet` once at this percent of the range.
    restart_at: Option<u32>,
    /// Seed for the peer-shuffle RNG.
    seed: u64,
}

/// Parse the command line; every flag is explicit, there are no defaults
/// except `--seed 0` and the discovered peer list when `--peers` is absent.
fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        data_dir: PathBuf::new(),
        blocks: 0,
        mode: String::new(),
        peers: String::new(),
        restart_at: None,
        seed: 0,
    };
    let mut it = env::args().skip(1);
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--data-dir" => {
                a.data_dir = PathBuf::from(it.next().ok_or("--data-dir needs a value")?)
            }
            "--blocks" => {
                a.blocks = it
                    .next()
                    .ok_or("--blocks needs a value")?
                    .parse()
                    .map_err(|e| format!("--blocks: {e}"))?
            }
            "--mode" => a.mode = it.next().ok_or("--mode needs a value")?,
            "--peers" => a.peers = it.next().ok_or("--peers needs a value")?,
            "--restart-at" => {
                let v: u32 = it
                    .next()
                    .ok_or("--restart-at needs a value")?
                    .parse()
                    .map_err(|e| format!("--restart-at: {e}"))?;
                if !(1..=99).contains(&v) {
                    return Err("--restart-at must be between 1 and 99".into());
                }
                a.restart_at = Some(v);
            }
            "--seed" => {
                a.seed = it
                    .next()
                    .ok_or("--seed needs a value")?
                    .parse()
                    .map_err(|e| format!("--seed: {e}"))?
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    if a.data_dir.as_os_str().is_empty() {
        return Err("--data-dir is required".into());
    }
    if a.blocks <= 6 {
        return Err(
            "--blocks must be greater than 6 (the range's upper end is the tip minus 6)".into(),
        );
    }
    if a.mode.is_empty() {
        return Err("--mode is required".into());
    }
    Ok(a)
}

/// Parse `host:port` peers and hold them to the mainnet port.
fn parse_peers(spec: &str) -> Result<Vec<Endpoint>, String> {
    if spec.is_empty() {
        return Ok(Vec::new());
    }
    spec.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let ep = Endpoint::parse(s).map_err(|e| format!("bad peer {s:?}: {e}"))?;
            if ep.port != MAINNET_P2P_PORT {
                return Err(format!(
                    "mainnet peers must be on port {MAINNET_P2P_PORT}, got {s:?}"
                ));
            }
            Ok(ep)
        })
        .collect()
}

/// Probe the embedded seed list (shuffled by `seed`) and keep the first
/// `MAX_SCAN_PEERS` that answer a TCP connect within 3 s.
fn discover_peers(seed: u64) -> Result<Vec<Endpoint>, String> {
    let doc: Value = serde_json::from_str(EMBEDDED_SEEDS)
        .map_err(|e| format!("seed list does not parse: {e}"))?;
    let seeds = doc
        .get("seeds")
        .and_then(Value::as_array)
        .ok_or("seed list has no 'seeds' array")?;
    let mut eps = Vec::new();
    for v in seeds {
        let host = v
            .get("host")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let port = v
            .get("port")
            .and_then(Value::as_u64)
            .unwrap_or(MAINNET_P2P_PORT as u64)
            .try_into()
            .unwrap_or(MAINNET_P2P_PORT);
        if !host.is_empty() {
            eps.push(Endpoint { host, port });
        }
    }
    if eps.is_empty() {
        return Err("the embedded seed list is empty".into());
    }
    let mut rng = Rng::new(seed);
    shuffle(&mut eps, &mut rng);
    let mut out = Vec::new();
    for e in &eps {
        let addr = endpoint_socket(e)?;
        if TcpStream::connect_timeout(&addr, Duration::from_secs(3)).is_ok() {
            out.push(e.clone());
            eprintln!(
                "[{}] discovered responding seed {}:{} ({} of {MAX_SCAN_PEERS})",
                stamp(),
                e.host,
                e.port,
                out.len()
            );
        }
        if out.len() == MAX_SCAN_PEERS {
            break;
        }
    }
    if out.len() < MIN_SCAN_PEERS {
        return Err(format!(
            "only {} embedded seeds answer; at least {MIN_SCAN_PEERS} are needed",
            out.len()
        ));
    }
    Ok(out)
}

/// `host:port` as a socket address (the hosts are IP literals from the
/// seed list or from `--peers`).
fn endpoint_socket(e: &Endpoint) -> Result<SocketAddr, String> {
    format!("{}:{}", e.host, e.port)
        .parse()
        .map_err(|err| format!("{}:{} is not a valid endpoint: {err}", e.host, e.port))
}

// ---------------------------------------------------------------------------
// Modes

/// One proxy's behaviour for its peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Passes bytes both ways.
    Good,
    /// Peer-to-wallet bytes at 24 KB/s (sleep between 4 KB pieces).
    Slow,
    /// Accepts, never answers, never closes.
    Dead,
    /// No listener at all, so the connect fails.
    Refuse,
    /// Good for 8 s of each connection, then closes it; new connects
    /// refused for 20 s, then accepted again.
    Drop,
    /// Good until 300 KB went to the wallet on that connection, then
    /// swallows everything (stays open).
    Mute,
}

impl Mode {
    /// The word used in `--mode`.
    const fn word(self) -> &'static str {
        match self {
            Mode::Good => "good",
            Mode::Slow => "slow",
            Mode::Dead => "dead",
            Mode::Refuse => "refuse",
            Mode::Drop => "drop",
            Mode::Mute => "mute",
        }
    }
}

/// Parse the `--mode` comma list: exactly one word per peer, each known.
fn parse_modes(spec: &str, n_peers: usize) -> Result<Vec<Mode>, String> {
    let words: Vec<&str> = spec
        .split(',')
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .collect();
    if words.len() != n_peers {
        return Err(format!(
            "--mode must name one word per peer ({n_peers}), got {}",
            words.len()
        ));
    }
    words
        .iter()
        .map(|w| match *w {
            "good" => Ok(Mode::Good),
            "slow" => Ok(Mode::Slow),
            "dead" => Ok(Mode::Dead),
            "refuse" => Ok(Mode::Refuse),
            "drop" => Ok(Mode::Drop),
            "mute" => Ok(Mode::Mute),
            other => Err(format!("unknown mode word {other:?}")),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Proxies

/// One proxy's configuration; the tests shorten the durations and the
/// mute threshold, everything else is fixed.
#[derive(Clone, Debug)]
struct ProxyConf {
    /// The behaviour.
    mode: Mode,
    /// The wallet-side address: `127.(idx+1).0.1:10226`.
    listen: SocketAddr,
    /// The real peer this proxy forwards to.
    target: SocketAddr,
    /// `slow`: peer-to-wallet byte rate.
    slow_rate_bps: u64,
    /// `slow`: the piece size slept between.
    slow_chunk: usize,
    /// `drop`: good-for time per connection.
    drop_good: Duration,
    /// `drop`: refusal window after the close.
    drop_refuse: Duration,
    /// `mute`: swallow after this many bytes went to the wallet.
    mute_after: u64,
}

impl ProxyConf {
    /// Production behaviour for `mode` at index `idx`.
    fn default_behavior(mode: Mode, idx: usize, target: SocketAddr) -> Self {
        let ip = Ipv4Addr::new(127, idx as u8 + 1, 0, 1);
        Self {
            mode,
            listen: SocketAddr::new(IpAddr::V4(ip), MAINNET_P2P_PORT),
            target,
            slow_rate_bps: SLOW_RATE_BPS,
            slow_chunk: SLOW_CHUNK,
            drop_good: DROP_GOOD,
            drop_refuse: DROP_REFUSE,
            mute_after: MUTE_AFTER,
        }
    }
}

/// A running proxy: one listener (none for `refuse`), an accept thread,
/// per-connection pump threads, and a stop switch. The accept thread OWNS
/// the listener; stopping it wakes the blocked `accept()` with a dummy
/// connect.
struct Proxy {
    /// The peer index (log prefix).
    idx: usize,
    /// The configuration (also what the logs say).
    conf: ProxyConf,
    /// The bound listener address (for tests; equals `conf.listen` for
    /// `refuse`).
    bound: SocketAddr,
    /// Stop switch: the accept loop leaves on it.
    stop: Arc<AtomicBool>,
    /// `drop`: connects until this instant are refused (immediately closed).
    refuse_until: Arc<Mutex<Instant>>,
    /// Live wallet-side sockets, closed by shutdown to unblock the pumps.
    live_sockets: Arc<Mutex<Vec<TcpStream>>>,
    /// Pump threads, joined by shutdown.
    pumps: Arc<Mutex<Vec<JoinHandle<()>>>>,
    /// The accept thread.
    accept: Option<JoinHandle<()>>,
}

impl Proxy {
    /// Bind the listener (except `refuse`), spawn the accept loop, log.
    fn start(idx: usize, conf: ProxyConf) -> Result<Self, String> {
        let listener = match conf.mode {
            Mode::Refuse => None,
            _ => Some(
                TcpListener::bind(conf.listen)
                    .map_err(|e| format!("proxy#{}: bind {}: {e}", idx, conf.listen))?,
            ),
        };
        let bound = listener
            .as_ref()
            .and_then(|l| l.local_addr().ok())
            .unwrap_or(conf.listen);
        let stop = Arc::new(AtomicBool::new(false));
        let refuse_until = Arc::new(Mutex::new(Instant::now()));
        let live_sockets = Arc::new(Mutex::new(Vec::new()));
        let pumps = Arc::new(Mutex::new(Vec::new()));
        let (accept, stop, refuse_until, live_sockets, pumps) = match listener {
            Some(l) => {
                let (s, r, ls, p) = (
                    Arc::clone(&stop),
                    Arc::clone(&refuse_until),
                    Arc::clone(&live_sockets),
                    Arc::clone(&pumps),
                );
                (
                    Some(Self::accept_loop(
                        idx,
                        conf.clone(),
                        l,
                        stop,
                        refuse_until,
                        live_sockets,
                        pumps,
                    )),
                    s,
                    r,
                    ls,
                    p,
                )
            }
            None => (None, stop, refuse_until, live_sockets, pumps),
        };
        if conf.mode == Mode::Refuse {
            log_event(
                idx,
                &conf.mode,
                &format!(
                    "no listener at {} (refuse mode) for target {}",
                    conf.listen, conf.target
                ),
            );
        } else {
            log_event(
                idx,
                &conf.mode,
                &format!("up: {bound} -> {} (mode {})", conf.target, conf.mode.word()),
            );
        }
        Ok(Self {
            idx,
            conf,
            bound,
            stop,
            refuse_until,
            live_sockets,
            pumps,
            accept,
        })
    }

    /// The bound wallet-side address.
    #[must_use]
    fn listen_addr(&self) -> SocketAddr {
        self.bound
    }

    /// Stop: flip the switch, wake the blocked `accept()` with a dummy
    /// connect, close the live sockets (the pumps' reads fail), join.
    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Refuse everything new while the threads wind down.
        *self.refuse_until.lock().unwrap_or_else(|e| e.into_inner()) =
            Instant::now() + Duration::from_secs(3600);
        if self.conf.mode != Mode::Refuse {
            let _ = TcpStream::connect_timeout(&self.bound, Duration::from_secs(1));
        }
        let socks: Vec<TcpStream> = self
            .live_sockets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(|s| s.try_clone().ok())
            .collect();
        for s in socks {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        if let Some(a) = self.accept.take() {
            let _ = a.join();
        }
        let handles: Vec<JoinHandle<()>> = self
            .pumps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        for h in handles {
            let _ = h.join();
        }
        log_event(self.idx, &self.conf.mode, "stopped");
    }

    /// The accept loop: owns the listener; accept, apply the drop refusal
    /// window, spawn pumps.
    fn accept_loop(
        idx: usize,
        conf: ProxyConf,
        listener: TcpListener,
        stop: Arc<AtomicBool>,
        refuse_until: Arc<Mutex<Instant>>,
        live_sockets: Arc<Mutex<Vec<TcpStream>>>,
        pumps: Arc<Mutex<Vec<JoinHandle<()>>>>,
    ) -> JoinHandle<()> {
        std::thread::spawn(move || {
            loop {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                match listener.accept() {
                    Ok((sock, addr)) => {
                        // Re-check after the wake: the flag computed before
                        // the blocking accept is stale — a connect that
                        // lands inside the drop window must still be closed.
                        let refused = Instant::now()
                            < *refuse_until.lock().unwrap_or_else(|e| e.into_inner());
                        if refused {
                            log_event(
                                idx,
                                &conf.mode,
                                &format!("refused connect from {addr} (drop window)"),
                            );
                            let _ = sock.shutdown(std::net::Shutdown::Both);
                            continue;
                        }
                        log_event(
                            idx,
                            &conf.mode,
                            &format!("connect from {addr} -> {}", conf.target),
                        );
                        match Self::pump_connection(
                            idx,
                            &conf,
                            sock,
                            Arc::clone(&stop),
                            live_sockets.clone(),
                            Arc::clone(&refuse_until),
                        ) {
                            Some(handles) => pumps
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .extend(handles),
                            None => {
                                // The socket was consumed by the pump; a failed
                                // clone drops it with the pump's locals.
                                log_event(
                                    idx,
                                    &conf.mode,
                                    "could not duplicate the socket; closing",
                                );
                            }
                        }
                    }
                    Err(e) => {
                        if stop.load(Ordering::SeqCst) {
                            break;
                        }
                        log_event(idx, &conf.mode, &format!("accept error: {e}"));
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        })
    }

    /// Spawn the per-connection pump threads for one accepted wallet
    /// socket. Returns their handles; `None` when a socket could not be
    /// duplicated (the caller closes the connection).
    fn pump_connection(
        idx: usize,
        conf: &ProxyConf,
        wallet: TcpStream,
        stop: Arc<AtomicBool>,
        live: Arc<Mutex<Vec<TcpStream>>>,
        refuse_until: Arc<Mutex<Instant>>,
    ) -> Option<Vec<JoinHandle<()>>> {
        live.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(wallet.try_clone().ok()?);
        match conf.mode {
            Mode::Refuse => Some(Vec::new()),
            Mode::Dead => {
                // Drain the wallet side so its writes do not block; never
                // write back, never close.
                let w = wallet;
                Some(vec![std::thread::spawn(move || {
                    let mut buf = [0u8; 65_536];
                    let mut w = w;
                    loop {
                        match w.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                    }
                })])
            }
            Mode::Good | Mode::Drop | Mode::Slow | Mode::Mute => {
                if stop.load(Ordering::SeqCst) {
                    let _ = wallet.shutdown(std::net::Shutdown::Both);
                    return None;
                }
                let peer = match TcpStream::connect_timeout(&conf.target, Duration::from_secs(10)) {
                    Ok(p) => p,
                    Err(e) => {
                        log_event(
                            idx,
                            &conf.mode,
                            &format!(
                                "upstream connect to {} failed: {e} — closing the wallet side",
                                conf.target
                            ),
                        );
                        let _ = wallet.shutdown(std::net::Shutdown::Both);
                        return Some(Vec::new());
                    }
                };
                live.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(peer.try_clone().ok()?);
                let w2 = wallet.try_clone().ok()?;
                let p2 = peer.try_clone().ok()?;
                let drop_pair = match conf.mode {
                    Mode::Drop => Some((wallet.try_clone().ok()?, peer.try_clone().ok()?)),
                    _ => None,
                };
                let mut v = Vec::new();
                let mode = conf.mode;
                if conf.mode == Mode::Mute {
                    // Two directions share one flag. The peer-to-wallet
                    // direction counts bytes; at the threshold it sets the
                    // flag and both directions start swallowing.
                    let muted = Arc::new(AtomicBool::new(false));
                    let muted2 = Arc::clone(&muted);
                    let mute_after = conf.mute_after;
                    v.push(std::thread::spawn(move || {
                        let mut w = wallet;
                        let mut p = peer;
                        let mut buf = vec![0u8; 65_536];
                        loop {
                            let n = match w.read(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => n,
                                Err(_) => break,
                            };
                            if muted.load(Ordering::SeqCst) {
                                continue;
                            }
                            if p.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                    }));
                    v.push(std::thread::spawn(move || {
                        let mut p = p2;
                        let mut w = w2;
                        let mut buf = vec![0u8; 65_536];
                        let mut passed = 0u64;
                        loop {
                            let n = match p.read(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => n,
                                Err(_) => break,
                            };
                            if muted2.load(Ordering::SeqCst) {
                                continue;
                            }
                            let take = (n as u64).min(mute_after - passed);
                            if take > 0 {
                                if w.write_all(&buf[..take as usize]).is_err() {
                                    break;
                                }
                                passed += take;
                                if passed >= mute_after && !muted2.swap(true, Ordering::SeqCst) {
                                    log_event(
                                        idx,
                                        &mode,
                                        &format!("muted after {} KB went to the wallet; swallowing both directions", mute_after / 1024),
                                    );
                                }
                            }
                        }
                    }));
                } else {
                    v.push(std::thread::spawn(move || {
                        let mut w = wallet;
                        let mut p = peer;
                        drain_copy(&mut w, &mut p);
                    }));
                    if conf.mode == Mode::Slow {
                        let rate = conf.slow_rate_bps;
                        let chunk = conf.slow_chunk;
                        v.push(std::thread::spawn(move || {
                            let (mut p, mut w) = (p2, w2);
                            throttled_copy(&mut p, &mut w, rate, chunk, idx);
                        }));
                    } else {
                        v.push(std::thread::spawn(move || {
                            let (mut p, mut w) = (p2, w2);
                            drain_copy(&mut p, &mut w);
                        }));
                    }
                }
                if let Some((dw, dp)) = drop_pair {
                    let ru = Arc::clone(&refuse_until);
                    let good = conf.drop_good;
                    let refuse = conf.drop_refuse;
                    v.push(std::thread::spawn(move || {
                        std::thread::sleep(good);
                        log_event(
                            idx,
                            &mode,
                            &format!("drop: closing after {good:?} of the connection"),
                        );
                        let _ = dw.shutdown(std::net::Shutdown::Both);
                        let _ = dp.shutdown(std::net::Shutdown::Both);
                        *ru.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now() + refuse;
                    }));
                }
                Some(v)
            }
        }
    }
}

/// Copy until EOF or error on either end.
fn drain_copy<W: Write>(from: &mut TcpStream, to: &mut W) {
    let mut buf = [0u8; 65_536];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        if to.write_all(&buf[..n]).is_err() {
            break;
        }
    }
}

/// Copy peer-to-wallet at `rate_bps`, sleeping proportionally after each
/// read (at most `chunk` bytes per piece).
fn throttled_copy(
    from: &mut TcpStream,
    to: &mut TcpStream,
    rate_bps: u64,
    chunk: usize,
    idx: usize,
) {
    let mut buf = vec![0u8; chunk];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        if to.write_all(&buf[..n]).is_err() {
            break;
        }
        let pause_us = (n as u128) * 1_000_000 / rate_bps as u128;
        log_event(
            idx,
            &Mode::Slow,
            &format!("throttled {n} bytes at {rate_bps} B/s"),
        );
        std::thread::sleep(Duration::from_micros(pause_us as u64));
    }
}

/// One line per event with a time stamp (connect, close, throttled, ...).
fn log_event(idx: usize, mode: &Mode, msg: &str) {
    eprintln!("[{}] proxy#{idx} [{}]: {msg}", stamp(), mode.word());
}

/// Unix seconds since the epoch as `1234567890.123`.
fn stamp() -> String {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!("{:.3}", d.as_secs_f64())
}

// ---------------------------------------------------------------------------
// Electrum (the truth)

/// A pinned-TLS Electrum client on its own current-thread runtime; every
/// method blocks the calling thread on one burst.
struct Electrum {
    /// The runtime that owns the client.
    rt: Runtime,
    /// The client (one curated server, whichever answered).
    client: rl_electrum::ElectrumClient,
}

impl Electrum {
    /// Connect to the first curated server that answers (pinned TLS).
    fn connect() -> Result<Self, String> {
        let rt = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("electrum runtime: {e}"))?;
        let pins = rl_core::electrum_pins::ElectrumPins::in_memory();
        let mut last = String::new();
        let client = rt
            .block_on(async {
                for server in CURATED_ELECTRUM_SERVERS {
                    let (host, port_s) = server
                        .split_once(':')
                        .ok_or_else(|| format!("bad curated server {server:?} (want host:port)"))?;
                    let port: u16 = port_s
                        .parse()
                        .map_err(|e| format!("bad curated server {server:?}: {e}"))?;
                    let ep = if port == 50002 {
                        rl_electrum::Endpoint::tls(host, port)
                    } else {
                        rl_electrum::Endpoint::tcp(host, port)
                    };
                    match rl_electrum::ElectrumClient::connect_pinned(&ep, &pins).await {
                        Ok(c) => return Ok(c.with_read_timeout(Duration::from_secs(30))),
                        Err(e) => last = e.to_string(),
                    }
                }
                Err::<rl_electrum::ElectrumClient, String>(format!(
                    "no curated electrum server is reachable (last error: {last})"
                ))
            })
            .map_err(|e| format!("electrum connect error: {e}"))?;
        eprintln!(
            "[{}] electrum: connected to {} (server version {:?})",
            stamp(),
            client.server(),
            client.server_info().version
        );
        Ok(Self { rt, client })
    }

    /// The block headers at `heights`, from Electrum (bursts of 8).
    ///
    /// One-param `blockchain.block.header(h)` replies with the 160-char hex
    /// of the raw wire header (the same contract `rl_spv::electrumx::decode_header`
    /// enforces for `build_header_batch`); the two-param form instead returns
    /// the checkpoint Merkle proof object (`{height, root, branch}`).
    fn headers(&mut self, heights: &[u64]) -> Result<Vec<BlockHeader>, String> {
        let mut out = Vec::with_capacity(heights.len());
        for chunk in heights.chunks(8) {
            let reqs: Vec<(&str, Value)> = chunk
                .iter()
                .map(|&h| ("blockchain.block.header", json!([h])))
                .collect();
            let resps = self
                .rt
                .block_on(self.client.request_many(&reqs))
                .map_err(|e| format!("electrum header burst: {e}"))?;
            for (h, v) in chunk.iter().zip(resps.iter()) {
                let s = v
                    .as_str()
                    .ok_or_else(|| format!("header reply for {h}: not a hex string"))?;
                if s.len() != 160 {
                    return Err(format!(
                        "header reply for {h}: hex is {} chars, expected 160",
                        s.len()
                    ));
                }
                let bytes = rl_electrum::decode_hex_string(v)
                    .map_err(|e| format!("header reply decode: {e}"))?;
                let hdr = BlockHeader::decode(&mut Decoder::new(&bytes))
                    .map_err(|e| format!("decode header at {h}: {e}"))?;
                out.push(hdr);
            }
        }
        Ok(out)
    }

    /// The history of one scripthash (txid + height per entry).
    ///
    /// Returns `Ok(None)` when the server refuses the history as too large
    /// (`ElectrumError::HistoryTooLarge`, over its 10k-entry cap): such an
    /// address is far outside the `{MIN_HIST}..={MAX_HIST}` keep window, so it
    /// is skipped, not an error.
    fn history(
        &mut self,
        scripthash: &str,
    ) -> Result<Option<Vec<rl_electrum::HistoryEntry>>, String> {
        match self
            .rt
            .block_on(self.client.scripthash_get_history(scripthash))
        {
            Ok(v) => Ok(Some(v)),
            Err(rl_electrum::ElectrumError::HistoryTooLarge { .. }) => {
                // The refused reply was not read to its end: that connection is done.
                *self = Self::connect()?;
                Ok(None)
            }
            Err(e) => Err(format!("history for {scripthash}: {e}")),
        }
    }

    /// The raw transactions for `ids` (bursts of 16).
    fn raw_txs(&mut self, ids: &[Txid]) -> Result<BTreeMap<Txid, RawTx>, String> {
        let mut out = BTreeMap::new();
        for chunk in ids.chunks(16) {
            let reqs: Vec<(&str, Value)> = chunk
                .iter()
                .map(|t| ("blockchain.transaction.get", json!([t.to_display_hex()])))
                .collect();
            let resps = self
                .rt
                .block_on(self.client.request_many(&reqs))
                .map_err(|e| format!("raw burst: {e}"))?;
            for (t, v) in chunk.iter().zip(resps.iter()) {
                let bytes = rl_electrum::decode_hex_string(v)
                    .map_err(|e| format!("raw reply for {}: {e}", t.to_display_hex()))?;
                let tx = RawTx::decode(&mut Decoder::new(&bytes))
                    .map_err(|e| format!("decode raw for {}: {e}", t.to_display_hex()))?;
                out.insert(*t, tx);
            }
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// Watch-set build

/// `n` sample heights spread evenly over `[tip - blocks, tip]`.
fn sample_heights(tip: u64, blocks: u64, n: usize) -> Vec<u64> {
    let lo = tip.saturating_sub(blocks);
    let span = tip - lo;
    (0..n)
        .map(|i| lo + span * i as u64 / (n - 1) as u64)
        .collect()
}

/// The P2PKH hash160s paid by the coinbase outputs of `blocks`, mapped to
/// the block indices that paid them.
fn coinbase_p2pkh_counts(blocks: &[Block]) -> BTreeMap<Hash160, BTreeSet<usize>> {
    let mut m: BTreeMap<Hash160, BTreeSet<usize>> = BTreeMap::new();
    for (i, b) in blocks.iter().enumerate() {
        let Some(cb) = b.transactions.first() else {
            continue;
        };
        for o in &cb.outputs {
            let Some(h) = p2pkh_hash(o.script.as_slice()) else {
                continue;
            };
            m.entry(h).or_default().insert(i);
        }
    }
    m
}

/// The hash160 a 25-byte P2PKH script pays, if it is one.
fn p2pkh_hash(script: &[u8]) -> Option<Hash160> {
    if script.len() != 25 || !Script::new(script.to_vec()).is_p2pkh() {
        return None;
    }
    let b: [u8; 20] = script[3..23].try_into().ok()?;
    Some(Hash160::from_stored(b))
}

/// The 25-byte P2PKH script paying `h`.
fn p2pkh_bytes(h: Hash160) -> Vec<u8> {
    let mut s = vec![0x76, 0xA9, 0x14];
    s.extend_from_slice(h.as_bytes());
    s.push(0x88);
    s.push(0xAC);
    s
}

/// Keep the hash160s paid in exactly ONE of the sampled blocks (that drops
/// the founder and pool addresses, which get paid round after round).
fn exactly_one_block(counts: &BTreeMap<Hash160, BTreeSet<usize>>) -> Vec<Hash160> {
    counts
        .iter()
        .filter(|(_, blocks)| blocks.len() == 1)
        .map(|(h, _)| *h)
        .collect()
}

// ---------------------------------------------------------------------------
// Transaction classification and comparison

/// What a found transaction does with respect to the watched hash160s.
#[derive(Debug, Default)]
struct TxClass {
    /// Some output pays a watched hash160 (a plain 25-byte P2PKH or an
    /// asset frame that starts with one).
    pays: bool,
    /// A watched hash160 appears in another script form (an asset output).
    asset_form: bool,
}

/// Classify one decoded transaction against the watched hash160s.
fn classify_tx(tx: &RawTx, watch: &BTreeSet<Hash160>) -> TxClass {
    let mut c = TxClass::default();
    for o in &tx.outputs {
        if let Some(h) = output_pays_watched(o.script.as_slice(), watch) {
            c.pays = true;
            if o.script.as_slice().len() > 25 {
                c.asset_form = true;
            }
            let _ = h;
        }
    }
    c
}

/// The watched hash160 an output script carries — in a plain 25-byte
/// P2PKH, or as the first frame of an asset script (an asset transfer to
/// that address).
fn output_pays_watched(script: &[u8], watch: &BTreeSet<Hash160>) -> Option<Hash160> {
    let h = p2pkh_hash(&script[..script.len().min(25)])?;
    if script.len() == 25 {
        watch.contains(&h).then_some(h)
    } else {
        let asset_frame = Script::new(script.to_vec()).is_asset_script();
        (asset_frame && watch.contains(&h)).then_some(h)
    }
}

/// Every output of the found transactions that pays the watch set, as
/// outpoints (deduplicated, sorted by (txid, vout)).
fn outpoints_paying_watched(
    txs: &BTreeMap<Txid, RawTx>,
    watch: &BTreeSet<Hash160>,
) -> Vec<OutPoint> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (id, tx) in txs {
        for (i, o) in tx.outputs.iter().enumerate() {
            if output_pays_watched(o.script.as_slice(), watch).is_some() {
                let op = OutPoint {
                    txid: *id,
                    vout: i as u32,
                };
                if seen.insert(op) {
                    out.push(op);
                }
            }
        }
    }
    out.sort_by_key(|a| (a.txid, a.vout));
    out
}

/// The set comparison of the two passes against the truth.
#[derive(Debug)]
struct CompareOut {
    /// History transactions that pay a watched hash160 but pass 1 missed.
    missing1: Vec<(Txid, u64)>,
    /// History transactions missing from pass 1 ∪ pass 2.
    missing_union: Vec<(Txid, u64)>,
    /// Transactions found that are not in the truth (anything above the
    /// range's upper end counts here too).
    extras: Vec<(Txid, u64)>,
    /// The extras whose output carries a watched hash160 in another script
    /// form (an asset output) — listed apart, they are not errors.
    asset_extras: Vec<(Txid, u64)>,
}

/// Payments of the test wallet: (transaction, amount).
type Entries = Vec<(Txid, u64)>;

/// Split the missing union into what a scan of the range must find and what
/// it can't: a transaction that pays no watched hash160 (`truth_paying`) and
/// spends none of `range_coins` (the watched coins received in the range).
fn split_older_spends(
    missing: &[(Txid, u64)],
    raws: &BTreeMap<Txid, RawTx>,
    truth_paying: &BTreeSet<Txid>,
    range_coins: &HashSet<OutPoint>,
) -> (Entries, Entries) {
    missing.iter().copied().partition(|(t, _)| {
        truth_paying.contains(t)
            || raws
                .get(t)
                .is_none_or(|tx| tx.inputs.iter().any(|i| range_coins.contains(&i.prev_out)))
    })
}

/// Compare the passes with the truth. `hi` is the range's upper end: finds
/// above it (the tail down to the tip) are extras by construction.
fn compare(
    found1: &BTreeSet<(Txid, u64)>,
    found2: &BTreeSet<(Txid, u64)>,
    truth: &BTreeSet<(Txid, u64)>,
    truth_paying: &BTreeSet<Txid>,
    asset_form: &BTreeSet<Txid>,
    hi: u64,
) -> CompareOut {
    let in_range = |set: &BTreeSet<(Txid, u64)>| {
        set.iter()
            .filter(|(_, h)| *h <= hi)
            .cloned()
            .collect::<BTreeSet<_>>()
    };
    let f1 = in_range(found1);
    let f2 = in_range(found2);
    let f1_ids: BTreeSet<Txid> = f1.iter().map(|(t, _)| *t).collect();
    let missing1: Vec<(Txid, u64)> = truth
        .iter()
        .filter(|(t, _)| truth_paying.contains(t) && !f1_ids.contains(t))
        .cloned()
        .collect();
    let union: BTreeSet<(Txid, u64)> = f1.union(&f2).cloned().collect();
    let missing_union: Vec<(Txid, u64)> = truth
        .iter()
        .filter(|e| !union.contains(e))
        .cloned()
        .collect();
    let extras: Vec<(Txid, u64)> = union
        .iter()
        .filter(|e| !truth.contains(e))
        .cloned()
        .collect();
    let asset_extras: Vec<(Txid, u64)> = extras
        .iter()
        .filter(|(t, _)| asset_form.contains(t))
        .cloned()
        .collect();
    CompareOut {
        missing1,
        missing_union,
        extras,
        asset_extras,
    }
}

// ---------------------------------------------------------------------------
// The scan passes

/// What one pass found and how it went.
#[derive(Debug)]
struct PassResult {
    /// Every `(txid, height)` the filter delivered (deduplicated).
    found: BTreeSet<(Txid, u64)>,
    /// The decoded transactions behind them.
    txs: BTreeMap<Txid, RawTx>,
    /// `scan_batch` errors retried from the last `scanned + 1`.
    retries: u32,
    /// The mid-session restarts of the `LiveNet`.
    restarts: u32,
    /// Batches returned.
    batches: u64,
    /// Withheld payments reported across the batches.
    withheld: usize,
    /// Peers banned for bad data across the batches.
    banned: usize,
    /// Wall time of the whole pass.
    wall: Duration,
}

/// Run one scan pass of `[lo, hi]` (the net scans to the tip; finds above
/// `hi` stay in `found` and the comparison treats them as extras).
///
/// The proxies are the ONLY endpoints. A `scan_batch` error is retried from
/// the last `scanned + 1` up to `MAX_RETRIES` times with `RETRY_DELAY`
/// between, as the app does. With `restart_at` the net is dropped once at
/// that percent of the range and a fresh one goes on.
fn scan_pass(
    label: &str,
    chain_dir: &Path,
    eps: &[(String, u16)],
    watch: &WatchSet,
    lo: u64,
    hi: u64,
    restart_at: Option<u32>,
) -> Result<PassResult, String> {
    let t0 = Instant::now();
    let mut net = LiveNet::new(Chain::Mainnet, chain_dir, eps.to_vec(), None)
        .map_err(|e| format!("{label}: LiveNet: {e}"))?;
    let restart_point = restart_at.map(|p| lo + (hi - lo) * p as u64 / 100);
    let mut restart_due = restart_point.is_some();
    let mut cursor = lo;
    let mut lowest_withheld: Option<u64> = None;
    let mut reasks = 0u32;
    let mut found = BTreeSet::new();
    let mut txs = BTreeMap::new();
    let mut retries = 0u32;
    let mut restarts = 0u32;
    let mut batches = 0u64;
    let mut withheld = 0usize;
    let mut banned = 0usize;

    loop {
        let batch = match net.scan_batch(watch, cursor) {
            Ok(b) => b,
            Err(LiveError::Cancelled) => return Err(format!("{label}: the scan was cancelled")),
            Err(e) => {
                retries += 1;
                if retries > MAX_RETRIES {
                    return Err(format!(
                        "{label}: {MAX_RETRIES} retries exhausted; last error at {cursor}: {e}"
                    ));
                }
                eprintln!(
                    "[{}] {}: scan_batch error at {}: {} — retry {} of {} from {} in {:?}",
                    stamp(),
                    label,
                    cursor,
                    e,
                    retries,
                    MAX_RETRIES,
                    cursor,
                    RETRY_DELAY
                );
                std::thread::sleep(RETRY_DELAY);
                continue;
            }
        };
        batches += 1;
        withheld += batch.withheld.len();
        banned += batch.banned.len();
        for (t, h) in &batch.withheld {
            eprintln!(
                "[{}] {}: withheld payment {} at height {} (re-asked at the pass end)",
                stamp(),
                label,
                t.to_display_hex(),
                h
            );
            lowest_withheld = Some(lowest_withheld.map_or(*h, |o: u64| o.min(*h)));
        }
        for ev in &batch.events {
            if let ScanEvent::Tx { tx, height, .. } = ev {
                let id = tx.txid();
                found.insert((id, *height));
                txs.entry(id).or_insert_with(|| tx.clone());
            }
        }
        eprintln!(
            "[{}] {}: batch to {} ({} events) — {} tx known so far",
            stamp(),
            label,
            batch.scanned,
            batch.events.len(),
            found.len()
        );
        if batch.done {
            // The range is scanned; if a payment went withheld, re-ask from
            // below the lowest one (a fresh session), capped.
            if let Some(hw) = lowest_withheld
                && hw >= lo
                && reasks < MAX_REASKS
            {
                reasks += 1;
                eprintln!(
                    "[{}] {}: re-asking from {} ({} withheld payment(s))",
                    stamp(),
                    label,
                    hw,
                    reasks
                );
                lowest_withheld = None;
                cursor = hw;
                continue;
            }
            break;
        }
        // P3-H7 (F20), exactly as the app's pump loop does it: the
        // withheld cap is a PERSISTED resume point (the next round /
        // pass re-asks from below it) — the LIVE cursor within this
        // pass always continues from `scanned + 1`, so a mid-pass
        // withheld never tears the running session down (the done
        // branch below re-asks from below the lowest one, capped).
        if restart_due && restart_point.unwrap_or(0) <= batch.scanned {
            restarts += 1;
            eprintln!(
                "[{}] {}: restarting the LiveNet at {} ({}% of the range)",
                stamp(),
                label,
                batch.scanned,
                restart_point.unwrap_or(0)
            );
            drop(net);
            net = LiveNet::new(Chain::Mainnet, chain_dir, eps.to_vec(), None)
                .map_err(|e| format!("{label}: LiveNet restart: {e}"))?;
            restart_due = false;
        }
        cursor = batch.scanned + 1;
    }
    Ok(PassResult {
        found,
        txs,
        retries,
        restarts,
        batches,
        withheld,
        banned,
        wall: t0.elapsed(),
    })
}

// ---------------------------------------------------------------------------
// The run

/// Everything `main` needs.
fn run() -> Result<u8, String> {
    let args = parse_args()?;
    let peers: Vec<Endpoint> = if args.peers.is_empty() {
        discover_peers(args.seed)?
    } else {
        parse_peers(&args.peers)?
    };
    if peers.len() < MIN_SCAN_PEERS {
        return Err(format!(
            "need at least {MIN_SCAN_PEERS} peers, got {}",
            peers.len()
        ));
    }
    let modes = parse_modes(&args.mode, peers.len())?;

    // One proxy per peer, each in its own loopback /16.
    let mut proxies = Vec::with_capacity(peers.len());
    for (i, (peer, mode)) in peers.iter().zip(modes.iter()).enumerate() {
        let conf = ProxyConf::default_behavior(*mode, i, endpoint_socket(peer)?);
        proxies.push(Proxy::start(i, conf)?);
    }
    let proxy_eps: Vec<(String, u16)> = proxies
        .iter()
        .map(|p| {
            let a = p.listen_addr();
            (a.ip().to_string(), a.port())
        })
        .collect();

    let t0 = Instant::now();
    let chain_dir = args.data_dir.join("mainnet");
    let std_params = Params::MAINNET;

    let mut electrum = Electrum::connect()?;

    // --- Headers. Through the GOOD proxies only, as the card allows:
    // the header pass settles its handshaken peers into this data dir's
    // address book, and the scan nets dial their own endpoints PLUS that
    // book (LiveNet tier-3 dial list). Real peers here would leak into
    // the scan's dial list and break the proxies-as-the-ONLY-endpoints
    // rehearsal; loopback proxies stay inside the proxy set.
    let header_eps: Vec<(String, u16)> = proxies
        .iter()
        .zip(modes.iter())
        .filter(|(_, m)| matches!(m, Mode::Good))
        .map(|(p, _)| {
            let a = p.listen_addr();
            (a.ip().to_string(), a.port())
        })
        .collect();
    if header_eps.len() < 2 {
        return Err("the header pass needs at least two 'good' peers in --mode".to_string());
    }
    let hnet = LiveNet::new(Chain::Mainnet, &chain_dir, header_eps, None)
        .map_err(|e| format!("header LiveNet: {e}"))?;
    let mut tip = hnet.headers().map_err(|e| format!("header pass 1: {e}"))?;
    let mut lo = tip.height.saturating_sub(args.blocks);
    if lo == 0 || !hnet.covers(lo) {
        if lo == 0 {
            return Err(format!(
                "--blocks {} is wider than the chain (tip {})",
                args.blocks, tip.height
            ));
        }
        eprintln!(
            "[{}] extending the header store down to cover {lo}",
            stamp()
        );
        hnet.set_cover_from(lo);
        tip = hnet.headers().map_err(|e| format!("header pass 2: {e}"))?;
        lo = tip.height.saturating_sub(args.blocks);
        if !hnet.covers(lo) {
            return Err(format!(
                "the header store does not cover {lo} even after extension (pending: {})",
                tip.extension_pending
            ));
        }
    }
    let hi = tip.height.saturating_sub(6);
    eprintln!(
        "[{}] tip {} (peers {}, agreed {}) — range [{} ..= {}] ({} blocks, upper = tip - 6)",
        stamp(),
        tip.height,
        tip.peers,
        tip.agreed,
        lo,
        hi,
        hi - lo
    );
    drop(hnet);

    // --- Watch set: 40 blocks, coinbase P2PKH pays, exactly-one-block.
    let heights = sample_heights(tip.height, args.blocks, SAMPLE_BLOCKS);
    let hdrs = electrum.headers(&heights)?;
    let fetcher =
        TcpSegmentFetcher::new(std_params.magic).with_read_timeout(Duration::from_secs(60));
    let hashes: Vec<BlockHash> = hdrs.iter().map(BlockHeader::hash).collect();
    let results = electrum.rt.block_on(fetcher.fetch_full_blocks(
        &[peers[0].clone()],
        &hashes,
        Some(Instant::now() + Duration::from_secs(600)),
    ));
    let mut blocks = Vec::with_capacity(SAMPLE_BLOCKS);
    let mut largest = 0usize;
    for (i, r) in results.into_iter().enumerate() {
        let b = r.map_err(|e| format!("fetch block {} (height {}): {e}", i, heights[i]))?;
        verify_full_block(&b, hdrs[i].merkle_root)
            .map_err(|e| format!("verify block at height {}: {e}", heights[i]))?;
        let mut enc = Encoder::new();
        b.encode(&mut enc).map_err(|e| e.to_string())?;
        largest = largest.max(enc.finish().len());
        blocks.push(b);
    }
    let counts = coinbase_p2pkh_counts(&blocks);
    let candidates = exactly_one_block(&counts);
    eprintln!(
        "[{}] sampled {} blocks via {}:{} (largest {} B): {} coinbase P2PKH pays, {} in exactly one block",
        stamp(),
        SAMPLE_BLOCKS,
        peers[0].host,
        peers[0].port,
        largest,
        counts.len(),
        candidates.len()
    );

    let mut kept: Vec<Hash160> = Vec::new();
    let mut hist_cache: BTreeMap<String, Vec<rl_electrum::HistoryEntry>> = BTreeMap::new();
    let mut too_large: BTreeSet<String> = BTreeSet::new();
    for h in &candidates {
        let sh = rl_electrum::scripthash_of_script(&p2pkh_bytes(*h)).to_display_hex();
        if too_large.contains(&sh) {
            continue;
        }
        let hist = match hist_cache.get(&sh) {
            Some(v) => v.clone(),
            None => match electrum.history(&sh)? {
                Some(v) => {
                    hist_cache.insert(sh.clone(), v.clone());
                    v
                }
                None => {
                    too_large.insert(sh.clone());
                    eprintln!(
                        "[{}] candidate {sh} over the electrum history cap (not in the keep window; skipped)",
                        stamp()
                    );
                    continue;
                }
            },
        };
        if (MIN_HIST..=MAX_HIST).contains(&hist.len()) {
            kept.push(*h);
            if kept.len() == MAX_ADDRESSES {
                break;
            }
        }
    }
    if kept.is_empty() {
        return Err(format!(
            "no candidate address has {MIN_HIST}..{MAX_HIST} history entries; nothing to scan"
        ));
    }
    eprintln!(
        "[{}] watch set: {} of {} candidates kept",
        stamp(),
        kept.len(),
        candidates.len()
    );

    // --- Truth: every history entry inside the range.
    let mut truth: BTreeSet<(Txid, u64)> = BTreeSet::new();
    let mut hist_total = 0usize;
    for h in &kept {
        let sh = rl_electrum::scripthash_of_script(&p2pkh_bytes(*h)).to_display_hex();
        let hist = hist_cache.get(&sh).cloned().ok_or_else(|| {
            format!("internal: no cached history for {sh} (every candidate was fetched)")
        })?;
        hist_total += hist.len();
        for e in &hist {
            if e.height >= 1 && (lo..=hi).contains(&(e.height as u64)) {
                truth.insert((e.tx_hash, e.height as u64));
            }
        }
    }
    eprintln!(
        "[{}] truth: {} history entries across {} addresses, {} in range",
        stamp(),
        hist_total,
        kept.len(),
        truth.len()
    );
    let truth_ids: Vec<Txid> = truth.iter().map(|(t, _)| *t).collect();
    let raws = electrum.raw_txs(&truth_ids)?;
    let watch160s: BTreeSet<Hash160> = kept.iter().copied().collect();
    let mut truth_paying = BTreeSet::new();
    let mut asset_form = BTreeSet::new();
    for (t, tx) in &raws {
        let c = classify_tx(tx, &watch160s);
        if c.pays {
            truth_paying.insert(*t);
        }
        if c.asset_form {
            asset_form.insert(*t);
        }
    }
    eprintln!(
        "[{}] of {} truth txs, {} pay a watched hash160 ({} in an asset form)",
        stamp(),
        raws.len(),
        truth_paying.len(),
        asset_form.len()
    );

    // --- Pass 1: the hash160s only, through the proxies as the ONLY
    // endpoints.
    let watch1 = WatchSet {
        hash160s: kept.clone(),
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    };
    let p1 = scan_pass(
        "pass1",
        &chain_dir,
        &proxy_eps,
        &watch1,
        lo,
        hi,
        args.restart_at,
    )?;
    let blocks_s = (hi - lo) as f64 / p1.wall.as_secs_f64().max(1e-9);
    eprintln!(
        "[{}] pass1: {} blocks in {:.1}s ({:.1} blocks/s), {} batches, {} tx found, {} withheld, {} banned, {} retries, {} restart(s)",
        stamp(),
        hi - lo,
        p1.wall.as_secs_f64(),
        blocks_s,
        p1.batches,
        p1.found.len(),
        p1.withheld,
        p1.banned,
        p1.retries,
        p1.restarts
    );

    // --- Pass 2: the same scan with every outpoint pass 1 found that pays
    // the watch set added.
    let outpoints = outpoints_paying_watched(&p1.txs, &watch160s);
    let watch2 = WatchSet {
        hash160s: kept.clone(),
        outpoints: outpoints.clone(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    };
    let p2 = scan_pass(
        "pass2",
        &chain_dir,
        &proxy_eps,
        &watch2,
        lo,
        hi,
        args.restart_at,
    )?;
    let blocks_s = (hi - lo) as f64 / p2.wall.as_secs_f64().max(1e-9);
    eprintln!(
        "[{}] pass2: {} blocks in {:.1}s ({:.1} blocks/s), {} batches, {} tx found, {} withheld, {} banned, {} retries, {} restart(s), {} outpoints added",
        stamp(),
        hi - lo,
        p2.wall.as_secs_f64(),
        blocks_s,
        p2.batches,
        p2.found.len(),
        p2.withheld,
        p2.banned,
        p2.retries,
        p2.restarts,
        outpoints.len()
    );

    // --- Tear the proxies down before the report.
    for p in proxies.iter_mut() {
        p.shutdown();
    }

    // --- Compare and report.
    let mut cmp = compare(&p1.found, &p2.found, &truth, &truth_paying, &asset_form, hi);
    let range_coins: HashSet<OutPoint> = outpoints_paying_watched(&raws, &watch160s)
        .into_iter()
        .collect();
    let (must_find, older) =
        split_older_spends(&cmp.missing_union, &raws, &truth_paying, &range_coins);
    cmp.missing_union = must_find;
    let asset_ids: BTreeSet<Txid> = cmp.asset_extras.iter().map(|(t, _)| *t).collect();
    let plain_extras: Vec<(Txid, u64)> = cmp
        .extras
        .iter()
        .filter(|(t, _)| !asset_ids.contains(t))
        .cloned()
        .collect();

    println!("== badnet report ==");
    for (i, (peer, mode)) in peers.iter().zip(modes.iter()).enumerate() {
        let la = proxies[i].listen_addr();
        println!(
            "  peer {}: {}:{} (mode {}, via {la})",
            i + 1,
            peer.host,
            peer.port,
            mode.word(),
        );
    }
    println!(
        "  tip: {} ({} peers, agreed {})",
        tip.height, tip.peers, tip.agreed
    );
    println!(
        "  range: [{} ..= {}] ({} blocks; upper end = tip - 6)",
        lo,
        hi,
        hi - lo
    );
    println!(
        "  sample: {SAMPLE_BLOCKS} blocks via {}:{} (largest {} B), {} coinbase P2PKH pays, {} exactly one block",
        peers[0].host,
        peers[0].port,
        largest,
        counts.len(),
        candidates.len()
    );
    println!(
        "  watch: {} addresses, {} history entries, {} truth entries in range ({} pay a watched hash160)",
        kept.len(),
        hist_total,
        truth.len(),
        truth_paying.len()
    );
    println!(
        "  pass1: {:.1} blocks/s, {} tx found, {} retries, {} restart(s)",
        blocks_s_of(&p1, hi, lo),
        p1.found.len(),
        p1.retries,
        p1.restarts
    );
    println!(
        "  pass2: {:.1} blocks/s, {} tx found, {} retries, {} restart(s), {} outpoints added",
        blocks_s_of(&p2, hi, lo),
        p2.found.len(),
        p2.retries,
        p2.restarts,
        outpoints.len()
    );
    println!(
        "  history entries: {hist_total} (truth in range: {})",
        truth.len()
    );
    println!("  missing payments in pass 1: {}", cmp.missing1.len());
    println!("  missing in the union: {}", cmp.missing_union.len());
    for (t, h) in &older {
        println!(
            "  spends only coins from before the range (not an error): {} @ {h}",
            t.to_display_hex()
        );
    }
    println!(
        "  extras: {} ({} asset-form, listed apart — not errors)",
        cmp.extras.len(),
        cmp.asset_extras.len()
    );
    println!("  total: {:.1}s", t0.elapsed().as_secs_f64());
    for (t, h) in cmp.asset_extras.iter().chain(cmp.extras.iter()).take(20) {
        if asset_ids.contains(t) {
            println!(
                "    asset-form extra: {} @ {h} (height mod 500 = {})",
                t.to_display_hex(),
                h % 500
            );
        }
    }
    for (t, h) in plain_extras.iter().take(20) {
        println!(
            "    extra: {} @ {h} (height mod 500 = {})",
            t.to_display_hex(),
            h % 500
        );
    }
    if cmp.missing1.is_empty() && cmp.missing_union.is_empty() {
        println!("RESULT: OK");
        Ok(0)
    } else {
        let n = cmp.missing1.len() + cmp.missing_union.len();
        println!("RESULT: MISSING {n}");
        let mut listed: BTreeSet<(Txid, u64)> = cmp.missing1.iter().copied().collect();
        for e in &cmp.missing_union {
            listed.insert(*e);
        }
        for (t, h) in listed.iter().take(20) {
            println!(
                "  missing: {} @ {h} (height mod 500 = {})",
                t.to_display_hex(),
                h % 500
            );
        }
        Ok(1)
    }
}

/// Blocks/s of a pass for the report.
fn blocks_s_of(p: &PassResult, hi: u64, lo: u64) -> f64 {
    (hi - lo) as f64 / p.wall.as_secs_f64().max(1e-9)
}

/// The entry point: exit 0 with `RESULT: OK`, exit 1 with
/// `RESULT: MISSING n` or a setup error.
fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("badnet: {e}");
            ExitCode::from(1)
        }
    }
}

// ---------------------------------------------------------------------------
// Tests

#[cfg(test)]
mod tests {
    use super::*;
    use rl_primitives::tx::AssetTransfer;
    use std::io::ErrorKind;

    /// A synthetic transaction with the given output scripts (no inputs).
    fn synth_tx(outputs: Vec<Vec<u8>>) -> RawTx {
        RawTx {
            version: 1,
            tx_type: 0,
            inputs: Vec::new(),
            outputs: outputs
                .into_iter()
                .map(|s| rl_primitives::tx::TxOut {
                    value: 1,
                    script: s,
                })
                .collect(),
            nlocktime: 0,
            extra_payload: Vec::new(),
        }
    }

    /// An asset-transfer script whose first frame is the P2PKH of `h`.
    fn asset_bytes(h: Hash160) -> Vec<u8> {
        Script::p2pkh_asset_transfer(
            h,
            &AssetTransfer {
                asset_id: "test-asset".to_string(),
                is_unique: false,
                unique_id: None,
                amount: 5,
            },
        )
        .expect("asset script builds")
        .as_bytes()
        .to_vec()
    }

    fn set_of(tx: &RawTx, height: u64) -> BTreeSet<(Txid, u64)> {
        BTreeSet::from([(tx.txid(), height)])
    }

    #[test]
    fn mode_parser_accepts_each_word() {
        assert_eq!(
            parse_modes("good,slow,dead,refuse,drop,mute", 6),
            Ok(vec![
                Mode::Good,
                Mode::Slow,
                Mode::Dead,
                Mode::Refuse,
                Mode::Drop,
                Mode::Mute
            ])
        );
    }

    #[test]
    fn mode_parser_rejects_wrong_count() {
        assert!(parse_modes("good,good", 3).is_err());
        assert!(parse_modes("good,good,good", 2).is_err());
        assert!(parse_modes("", 1).is_err());
    }

    #[test]
    fn mode_parser_rejects_unknown_word() {
        assert!(parse_modes("good,frobnicate", 2).is_err());
    }

    #[test]
    fn exactly_one_block_drops_multi_block_payers() {
        let h_a = Hash160::from_stored([1u8; 20]);
        let h_b = Hash160::from_stored([2u8; 20]);
        let h_d = Hash160::from_stored([3u8; 20]);
        let mut counts = BTreeMap::new();
        counts.insert(h_a, BTreeSet::from([0usize]));
        counts.insert(h_b, BTreeSet::from([0usize, 7]));
        counts.insert(h_d, BTreeSet::from([11usize]));
        assert_eq!(exactly_one_block(&counts), vec![h_a, h_d]);
    }

    #[test]
    fn sample_heights_spread_evenly() {
        let hs = sample_heights(1000, 39, 40);
        assert_eq!(hs.len(), 40);
        assert_eq!(hs.first().copied(), Some(961));
        assert_eq!(hs.last().copied(), Some(1000));
        assert!(hs.windows(2).all(|w| w[0] <= w[1]));
    }

    #[test]
    fn a_spend_of_older_coins_is_split_off_the_missing() {
        let h = Hash160::from_stored([9u8; 20]);
        let other = Hash160::from_stored([8u8; 20]);
        let spend = |op: OutPoint| {
            let mut tx = synth_tx(vec![p2pkh_bytes(other)]);
            tx.inputs.push(rl_primitives::tx::TxIn {
                prev_out: op,
                script_sig: Vec::new(),
                sequence: u32::MAX,
            });
            tx
        };
        let coin = synth_tx(vec![p2pkh_bytes(h)]);
        let in_range = OutPoint {
            txid: coin.txid(),
            vout: 0,
        };
        let before = OutPoint {
            txid: coin.txid(),
            vout: 7,
        };
        let (new, old) = (spend(in_range), spend(before));
        let unknown = synth_tx(vec![p2pkh_bytes(other), p2pkh_bytes(other)]).txid();
        let missing = [
            (coin.txid(), 1),
            (new.txid(), 2),
            (old.txid(), 3),
            (unknown, 4),
        ];
        let paying = BTreeSet::from([coin.txid()]);
        let raws = BTreeMap::from([
            (coin.txid(), coin.clone()),
            (new.txid(), new.clone()),
            (old.txid(), old.clone()),
        ]);
        let (must, older) =
            split_older_spends(&missing, &raws, &paying, &HashSet::from([in_range]));
        assert_eq!(must, vec![missing[0], missing[1], missing[3]]);
        assert_eq!(older, vec![missing[2]]);
    }

    #[test]
    fn outpoints_pick_only_paying_outputs() {
        let h = Hash160::from_stored([9u8; 20]);
        let other = Hash160::from_stored([8u8; 20]);
        let watch: BTreeSet<Hash160> = BTreeSet::from([h]);
        let pay = synth_tx(vec![p2pkh_bytes(h), p2pkh_bytes(other)]);
        let pay_id = pay.txid();
        let asset = synth_tx(vec![asset_bytes(h)]);
        let asset_id = asset.txid();
        let none = synth_tx(vec![p2pkh_bytes(other)]);
        let none_id = none.txid();
        let txs: BTreeMap<Txid, RawTx> =
            BTreeMap::from([(pay_id, pay), (asset_id, asset), (none_id, none)]);
        let outs = outpoints_paying_watched(&txs, &watch);
        assert_eq!(outs.len(), 2);
        assert!(outs.iter().any(|o| o.txid == asset_id && o.vout == 0));
        let plain: Vec<(Txid, u32)> = outs.iter().map(|o| (o.txid, o.vout)).collect();
        assert!(plain.contains(&(pay_id, 0)));
        assert!(plain.iter().all(|(_, v)| *v == 0));
        assert!(!plain.contains(&(none_id, 0)));
    }

    #[test]
    fn set_compare_finds_missing_and_lists_asset_extras() {
        let h = Hash160::from_stored([9u8; 20]);
        let other = Hash160::from_stored([8u8; 20]);

        let a = synth_tx(vec![p2pkh_bytes(h)]);
        let b = synth_tx(vec![asset_bytes(h)]);
        let x = synth_tx(vec![asset_bytes(h)]);
        let o = synth_tx(vec![p2pkh_bytes(other)]);

        let found1 = set_of(&a, 10);
        let mut found2 = set_of(&b, 20);
        found2.insert((x.txid(), 40));
        let mut truth = set_of(&a, 10);
        truth.insert((b.txid(), 20));
        truth.insert((o.txid(), 30));
        let truth_paying: BTreeSet<Txid> = BTreeSet::from([a.txid(), b.txid()]);
        let asset_form: BTreeSet<Txid> = BTreeSet::from([x.txid()]);

        let cmp = compare(&found1, &found2, &truth, &truth_paying, &asset_form, 100);
        // pass 1 missed b (a paying truth tx).
        assert_eq!(cmp.missing1, vec![(b.txid(), 20)]);
        // the union covers the whole truth (a, b) — o@30 is a spend the
        // watch set of pass 2 should catch; it is NOT here, so it is
        // missing from the union too.
        assert!(cmp.missing_union.iter().any(|(t, _)| *t == o.txid()));
        assert_eq!(cmp.asset_extras, vec![(x.txid(), 40)]);
        assert!(cmp.extras.iter().any(|(t, _)| *t == x.txid()));

        // With o found as well, the union is complete.
        let mut found2b = found2;
        found2b.insert((o.txid(), 30));
        let cmp2 = compare(&found1, &found2b, &truth, &truth_paying, &asset_form, 100);
        assert!(cmp2.missing_union.is_empty());
        assert_eq!(cmp2.missing1, vec![(b.txid(), 20)]);
    }

    #[test]
    fn classify_plain_p2pkh_is_payment() {
        let h = Hash160::from_stored([9u8; 20]);
        let watch: BTreeSet<Hash160> = BTreeSet::from([h]);
        let tx = synth_tx(vec![p2pkh_bytes(h)]);
        let c = classify_tx(&tx, &watch);
        assert!(c.pays);
        assert!(!c.asset_form);
    }

    #[test]
    fn classify_asset_output_is_payment_in_another_form() {
        let h = Hash160::from_stored([9u8; 20]);
        let watch: BTreeSet<Hash160> = BTreeSet::from([h]);
        let tx = synth_tx(vec![asset_bytes(h)]);
        let c = classify_tx(&tx, &watch);
        assert!(c.pays);
        assert!(c.asset_form);
    }

    /// The throttle delivers 200 KB at 24 KB/s within 20%.
    #[test]
    fn throttle_24kbps_within_20_percent() {
        let peer = TcpListener::bind("127.0.0.1:0").expect("bind peer");
        let peer_addr = peer.local_addr().expect("peer addr");
        let peer_thread = std::thread::spawn(move || {
            let (mut sock, _) = peer.accept().expect("peer accept");
            let payload = vec![0xABu8; 200 * 1024];
            assert!(sock.write_all(&payload).is_ok());
            // Keep the socket open until the reader has everything.
            std::thread::sleep(Duration::from_secs(6));
        });
        let listen: SocketAddr = "127.150.0.1:10226".parse().expect("listen addr");
        let conf = ProxyConf {
            mode: Mode::Slow,
            listen,
            target: peer_addr,
            slow_rate_bps: SLOW_RATE_BPS,
            slow_chunk: SLOW_CHUNK,
            drop_good: DROP_GOOD,
            drop_refuse: DROP_REFUSE,
            mute_after: MUTE_AFTER,
        };
        let mut proxy = Proxy::start(150, conf).expect("proxy starts");
        let t0 = Instant::now();
        let mut wallet = TcpStream::connect(proxy.listen_addr()).expect("dial proxy");
        let mut received = 0usize;
        let mut sink = vec![0u8; 200 * 1024];
        while received < sink.len() {
            let n = wallet.read(&mut sink[received..]).expect("read");
            if n == 0 {
                break;
            }
            received += n;
        }
        let elapsed = t0.elapsed().as_secs_f64();
        let expected = (200 * 1024) as f64 / SLOW_RATE_BPS as f64;
        assert_eq!(received, 200 * 1024);
        assert!(
            (elapsed - expected).abs() <= 0.2 * expected,
            "elapsed {elapsed:.3}s vs expected {expected:.3}s"
        );
        proxy.shutdown();
        peer_thread.join().expect("peer joins");
    }

    /// `drop`: good for a while, closes, refuses new connects, accepts
    /// again after the window.
    #[test]
    fn drop_closes_then_refuses_then_resumes() {
        let peer = TcpListener::bind("127.0.0.1:0").expect("bind peer");
        let peer_addr = peer.local_addr().expect("peer addr");
        let feeder = std::thread::spawn(move || {
            // Exactly two connections reach the peer: w1 and w3. The
            // refused w2 is closed by the proxy before any upstream
            // connect, so a third accept would block forever.
            for _ in 0..2 {
                let (mut sock, _) = peer.accept().expect("peer accept");
                std::thread::spawn(move || {
                    let mut b = [0u8; 1];
                    for _ in 0..40 {
                        std::thread::sleep(Duration::from_millis(50));
                        let _ = sock.write_all(&b);
                        let _ = sock.read(&mut b);
                    }
                });
            }
        });
        let listen: SocketAddr = "127.151.0.1:10226".parse().expect("listen addr");
        let conf = ProxyConf {
            mode: Mode::Drop,
            listen,
            target: peer_addr,
            slow_rate_bps: SLOW_RATE_BPS,
            slow_chunk: SLOW_CHUNK,
            drop_good: Duration::from_millis(200),
            drop_refuse: Duration::from_millis(1500),
            mute_after: MUTE_AFTER,
        };
        let drop_refuse = conf.drop_refuse;
        let mut proxy = Proxy::start(151, conf).expect("proxy starts");
        let t0 = Instant::now();
        // First connection: some data, then the drop close.
        let mut w1 = TcpStream::connect(proxy.listen_addr()).expect("dial w1");
        w1.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let mut got1 = 0u8;
        while let Ok(n) = w1.read(&mut [0u8; 1]) {
            if n == 0 {
                break;
            }
            got1 += 1;
        }
        let closed_at = t0.elapsed();
        assert!(got1 >= 1, "expected data before the drop, got {got1}");
        assert!(
            (100..=2000).contains(&closed_at.as_millis()),
            "closed after {closed_at:?} (want ~200 ms)"
        );
        // Inside the refuse window: connects are refused (immediate EOF).
        wait_until(|| t0.elapsed() >= closed_at + Duration::from_millis(50));
        let mut w2 = TcpStream::connect(proxy.listen_addr()).expect("dial w2");
        w2.set_read_timeout(Some(Duration::from_millis(800)))
            .expect("timeout");
        let n2 = w2.read(&mut [0u8; 1]).unwrap_or(0);
        assert_eq!(n2, 0, "a refused connect should close immediately");
        // After the window: connects are accepted and flow again.
        wait_until(|| t0.elapsed() >= closed_at + drop_refuse + Duration::from_millis(200));
        let mut w3 = TcpStream::connect(proxy.listen_addr()).expect("dial w3");
        w3.set_read_timeout(Some(Duration::from_secs(3)))
            .expect("timeout");
        let mut got3 = 0u8;
        let mut eof = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if got3 > 0 || eof || Instant::now() >= deadline {
                break;
            }
            match w3.read(&mut [0u8; 1]) {
                Ok(n) => {
                    if n > 0 {
                        got3 = 1;
                    } else {
                        eof = true;
                    }
                }
                Err(_) => {}
            }
        }
        assert!(got3 >= 1, "expected data again after the refuse window");
        proxy.shutdown();
        feeder.join().expect("feeder joins");
    }

    /// `mute`: exact cutoff at the threshold, then silence on an open
    /// socket.
    #[test]
    fn mute_swallows_after_threshold() {
        let peer = TcpListener::bind("127.0.0.1:0").expect("bind peer");
        let peer_addr = peer.local_addr().expect("peer addr");
        let feeder = std::thread::spawn(move || {
            let (mut sock, _) = peer.accept().expect("peer accept");
            let kilo = vec![0u8; 1024];
            for _ in 0..20 {
                std::thread::sleep(Duration::from_millis(50));
                if sock.write_all(&kilo).is_err() {
                    break;
                }
            }
            std::thread::sleep(Duration::from_secs(2));
        });
        let listen: SocketAddr = "127.152.0.1:10226".parse().expect("listen addr");
        let conf = ProxyConf {
            mode: Mode::Mute,
            listen,
            target: peer_addr,
            slow_rate_bps: SLOW_RATE_BPS,
            slow_chunk: SLOW_CHUNK,
            drop_good: DROP_GOOD,
            drop_refuse: DROP_REFUSE,
            mute_after: 2048,
        };
        let mut proxy = Proxy::start(152, conf).expect("proxy starts");
        let mut wallet = TcpStream::connect(proxy.listen_addr()).expect("dial");
        wallet
            .set_read_timeout(Some(Duration::from_millis(400)))
            .expect("timeout");
        let mut total = 0u64;
        let mut buf = [0u8; 4096];
        let mut idle = Instant::now();
        loop {
            match wallet.read(&mut buf) {
                Ok(0) => panic!("the connection closed (mute must stay open)"),
                Ok(n) => {
                    total += n as u64;
                    idle = Instant::now();
                }
                Err(e) if e.kind() == ErrorKind::TimedOut || e.kind() == ErrorKind::WouldBlock => {
                    if idle.elapsed() >= Duration::from_millis(400) {
                        break;
                    }
                }
                Err(e) => panic!("read error {e}"),
            }
        }
        assert_eq!(total, 2048, "the cutoff must land exactly on the threshold");
        proxy.shutdown();
        feeder.join().expect("feeder joins");
    }

    /// Poll `pred` until it holds (max 10 s), as a test polling loop.
    fn wait_until(pred: impl Fn() -> bool) {
        let t0 = Instant::now();
        while !pred() {
            assert!(t0.elapsed() < Duration::from_secs(10), "wait timed out");
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}
