//! P4F-12 (decision 3): the SOCKS5 proxy carries *every* P2P connection,
//! failing closed — not just `restore --fast` (P4F-8 did the CLI half;
//! this is the P2P half).
//!
//! Test A (needs the regtest harness): a test-local SOCKS5 relay in
//! front of the regtest node's P2P port — `rl-cli sync --socks5
//! socks5://127.0.0.1:<relay>` reaches steady state and the relay saw
//! the connections (at least one per `--connect` endpoint, all to node
//! ports — the proxy is the wallet's only route to the mesh).
//!
//! Test B (no harness): the same `sync` pointed at a loopback target
//! with `--socks5 socks5://127.0.0.1:1` (a dead proxy) — the command
//! fails and the target saw **zero** direct connections (fail closed:
//! a proxy failure is a connection error, never a silent direct dial).
//!
//! Runs live like [`e2e_regtest`]; test A skips when the harness env is
//! absent, test B always runs.

#![allow(clippy::expect_used, clippy::unwrap_used)]

/// P6-V42 (finding 070 item 5): an early return's marker goes straight to
/// stderr, past libtest's output capture, so a plain `cargo test` shows what
/// did not run (`eprintln!` output of a passing test is swallowed). The gates
/// run `--nocapture` and see the same line either way.
macro_rules! early_return {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), $($arg)*);
    }};
}

use assert_cmd::Command;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// One CONNECT seen by the relay (what the wallet dialed, pre-proxy).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Connect {
    host: String,
    port: u16,
}

/// Test-local SOCKS5 relay: accepts SOCKS5 clients on an ephemeral
/// port, forwards each CONNECT's tunnel to the target over loopback,
/// and records every CONNECT it saw.
struct Relay {
    port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    seen: Arc<Mutex<Vec<Connect>>>,
}

impl Relay {
    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (port_tx, port_rx) = std::sync::mpsc::channel::<u16>();
        let thread_stop = stop.clone();
        let thread_seen = seen.clone();
        let thread = std::thread::Builder::new()
            .name("socks5-relay".into())
            .spawn(move || {
                let listener = TcpListener::bind("127.0.0.1:0").expect("relay bind");
                let port = listener.local_addr().expect("relay addr").port();
                port_tx.send(port).expect("relay port channel");
                listener.set_nonblocking(true).expect("relay nonblocking");
                loop {
                    match listener.accept() {
                        Ok((client, _)) => {
                            client
                                .set_nonblocking(false)
                                .expect("relay client blocking");
                            let seen = thread_seen.clone();
                            std::thread::Builder::new()
                                .name("socks5-relay-client".into())
                                .spawn(move || serve_client(client, &seen))
                                .expect("relay client thread");
                        }
                        Err(e)
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                && !thread_stop.load(Ordering::SeqCst) =>
                        {
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }
                        _ => break,
                    }
                }
            })
            .expect("relay thread");
        let port = port_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("relay port");
        Self {
            port,
            stop,
            thread: Some(thread),
            seen,
        }
    }

    /// Every CONNECT the relay saw, in order.
    fn connects(&self) -> Vec<Connect> {
        self.seen.lock().expect("relay seen lock").clone()
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// One accepted SOCKS5 client: greeting + CONNECT + bidirectional
/// tunnel forward until either end closes.
fn serve_client(client: TcpStream, seen: &Arc<Mutex<Vec<Connect>>>) {
    if let Err(e) = handle_client(client, seen) {
        eprintln!("relay: client session ended early: {e}");
    }
}

/// Returns Ok(()) when the CONNECT was served (tunnel copied to EOF on
/// both directions).
fn handle_client(mut client: TcpStream, seen: &Arc<Mutex<Vec<Connect>>>) -> std::io::Result<()> {
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(30)))
        .map_err(std::io::Error::other)?;
    // SOCKS5 greeting: [ver=5, nmethods, methods...], no-auth only.
    let mut head = [0u8; 2];
    client.read_exact(&mut head)?;
    if head[0] != 5 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "not a SOCKS5 greeting",
        ));
    }
    let mut methods = vec![0u8; head[1] as usize];
    client.read_exact(&mut methods)?;
    client.write_all(&[5, 0])?; // no-auth selected
    // CONNECT request: [5, 1, 0, atyp, addr..., port BE].
    let mut req = [0u8; 4];
    client.read_exact(&mut req)?;
    let atyp = req[3];
    let addr: Vec<u8> = match atyp {
        1 => {
            let mut b = [0u8; 4];
            client.read_exact(&mut b)?;
            b.to_vec()
        }
        3 => {
            let mut lb = [0u8; 1];
            client.read_exact(&mut lb)?;
            let mut b = vec![0u8; lb[0] as usize];
            client.read_exact(&mut b)?;
            b
        }
        4 => {
            let mut b = [0u8; 16];
            client.read_exact(&mut b)?;
            b.to_vec()
        }
        _ => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unsupported address type {atyp}"),
            ));
        }
    };
    let mut pb = [0u8; 2];
    client.read_exact(&mut pb)?;
    let port = u16::from_be_bytes(pb);
    let host = match atyp {
        1 => format!("{}.{}.{}.{}", addr[0], addr[1], addr[2], addr[3]),
        _ => String::from_utf8_lossy(&addr).into_owned(),
    };
    // Record BEFORE dialing: even a refused tunnel proves the wallet
    // routed through the proxy.
    seen.lock().expect("relay seen lock").push(Connect {
        host: host.clone(),
        port,
    });
    // Serve the tunnel: forward both ways until either end closes.
    let outbound = TcpStream::connect((host.as_str(), port)).inspect_err(|_| {
        let _ = client.write_all(&[5, 6, 0, 1, 0, 0, 0, 0, 0, 0]); // host unreachable
    })?;
    let mut outbound = outbound;
    let reply = build_connect_reply(atyp, &addr, pb);
    client.write_all(&reply)?;
    let mut outbound_write = outbound.try_clone()?;
    let mut client_write = client.try_clone()?;
    let f1 = std::thread::spawn(move || {
        let _ = copy_to(&mut client, &mut outbound_write);
        let _ = client.shutdown(std::net::Shutdown::Both);
    });
    let f2 = std::thread::spawn(move || {
        let _ = copy_to(&mut outbound, &mut client_write);
        let _ = outbound.shutdown(std::net::Shutdown::Both);
    });
    let _ = f1.join();
    let _ = f2.join();
    Ok(())
}

fn build_connect_reply(atyp: u8, addr: &[u8], pb: [u8; 2]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + addr.len() + 2);
    out.extend_from_slice(&[5u8, 0, 0, atyp]);
    out.extend_from_slice(addr);
    out.extend_from_slice(&pb);
    out
}

fn copy_to(from: &mut TcpStream, to: &mut TcpStream) -> std::io::Result<()> {
    let mut buf = [0u8; 8192];
    loop {
        let n = from.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        to.write_all(&buf[..n])?;
    }
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

/// The harness env path: `$RL_REGTEST_ENV` or the harness default.
fn env_json_path() -> PathBuf {
    if let Ok(p) = std::env::var("RL_REGTEST_ENV")
        && !p.is_empty()
    {
        return PathBuf::from(p);
    }
    repo_root()
        .join("tools")
        .join("regtest")
        .join("regtest-env.json")
}

/// The regtest node P2P ports from the env json (all nodes — the e2e
/// `--connect` shape).
fn node_p2p_ports() -> Result<Vec<u16>, String> {
    let path = env_json_path();
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("no regtest env ({}): {e}", path.display()))?;
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("bad env json: {e}"))?;
    let mut ports = Vec::new();
    for n in v["nodes"].as_array().cloned().unwrap_or_default() {
        if let Some(p) = n["p2p_port"].as_u64() {
            ports.push(p as u16);
        }
    }
    if ports.is_empty() {
        return Err(format!(
            "env json {} has no nodes with p2p ports",
            path.display()
        ));
    }
    Ok(ports)
}

fn cli(args: &[&str]) -> std::process::Output {
    let mut c = Command::cargo_bin("rl-cli").expect("rl-cli binary is built by cargo test");
    c.env_remove("RL_DATA_DIR");
    c.env_remove("RL_VAULT_PASSWORD");
    c.args(args);
    c.output().expect("rl-cli run")
}

fn fresh_dir(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "rl-cli-socks5-p2p-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ))
}

/// Test A: the relay carries `sync` to steady state and saw the
/// connections — at least one per `--connect` endpoint, all to node
/// ports (the proxy is the wallet's only route to the mesh).
#[test]
fn socks5_relay_carries_sync_to_steady_state() {
    let Ok(ports) = node_p2p_ports() else {
        early_return!(
            "E2E-SKIP: socks5_relay_carries_sync_to_steady_state: no harness ({})",
            env_json_path().display()
        );
        return;
    };
    let relay = Relay::start();
    let dir = fresh_dir("sync");
    let endpoints = ports
        .iter()
        .map(|p| format!("127.0.0.1:{p}"))
        .collect::<Vec<_>>()
        .join(",");
    let socks5 = format!("socks5://127.0.0.1:{}", relay.port);
    let out = cli(&[
        "sync",
        "--data-dir",
        dir.to_str().expect("utf8"),
        "--network",
        "regtest",
        "--connect",
        &endpoints,
        "--socks5",
        &socks5,
        "--timeout",
        "180s",
        "--json",
    ]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "sync through the SOCKS5 relay must reach steady state (exit {:?}): {stderr}\n{stdout}",
        out.status.code()
    );
    let seen = relay.connects();
    let node_ports: std::collections::BTreeSet<u16> = ports.iter().copied().collect();
    assert!(
        seen.len() >= ports.len(),
        "the relay saw {} connection(s) for {} endpoint(s) — the wallet did not route P2P \
through --socks5\n{stderr}",
        seen.len(),
        ports.len()
    );
    assert!(
        seen.iter()
            .all(|c| c.host == "127.0.0.1" && node_ports.contains(&c.port)),
        "relay saw a connection to a non-node target: {seen:?}"
    );
    println!(
        "relay carried sync to steady state; CONNECTs: {} (targets: {:?})",
        seen.len(),
        seen.iter().map(|c| c.port).collect::<Vec<_>>()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Test B: a dead proxy fails closed — `sync` fails and the target saw
/// zero direct connections (no silent fallback to a direct dial).
#[test]
fn dead_proxy_fails_closed_without_direct_connection() {
    // The target: a plain TCP listener counting direct accepts.
    let listener = TcpListener::bind("127.0.0.1:0").expect("target bind");
    let target: SocketAddr = listener.local_addr().expect("target addr");
    listener.set_nonblocking(true).expect("target nonblocking");
    let count = Arc::new(AtomicUsize::new(0));
    let count_t = count.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_t = stop.clone();
    let counter = std::thread::spawn(move || {
        loop {
            match listener.accept() {
                Ok((conn, _)) => {
                    count_t.fetch_add(1, Ordering::SeqCst);
                    drop(conn);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if stop_t.load(Ordering::SeqCst) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                _ => break,
            }
        }
    });
    let dir = fresh_dir("deadproxy");
    let out = cli(&[
        "sync",
        "--data-dir",
        dir.to_str().expect("utf8"),
        "--network",
        "regtest",
        "--connect",
        &format!("127.0.0.1:{target}"),
        "--socks5",
        "socks5://127.0.0.1:1",
        "--timeout",
        "30s",
        "--json",
    ]);
    let direct = count.load(Ordering::SeqCst);
    stop.store(true, Ordering::SeqCst);
    let _ = counter.join();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(
        out.status.code(),
        Some(0),
        "sync with a dead proxy must NOT reach steady state (exit 0 means it connected
direct, bypassing the proxy): {stderr}"
    );
    assert_eq!(
        direct, 0,
        "the target saw {direct} DIRECT connection(s) — fail-closed violated (a proxy
failure must be a connection error, never a silent direct dial)\n{stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
    println!(
        "dead proxy failed closed: exit {:?}, direct connections: 0",
        out.status.code()
    );
}
