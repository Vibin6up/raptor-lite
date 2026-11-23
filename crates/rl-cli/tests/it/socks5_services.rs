//! P4F-8: `--socks5` must reach every command's `CoreConfig`.
//!
//! The service client (price, update check, IPFS preview) is built from
//! `CoreConfig.socks5` (rl-core `api.rs` `build_service_client`); before
//! P4F-8 every command except `restore --fast` passed a literal `None`, so
//! with a proxy configured CoinGecko/GitHub/IPFS were contacted from the
//! user's real IP. These tests pin the CLI side; the P2P side lands in
//! P4F-12 (the v0 P2P layer still connects direct, deliberately).
//!
//! Both tests run `--network regtest` in a fresh temp dir and touch no
//! external network:
//!
//! 1. `price_dead_proxy_never_direct`: `--socks5 socks5://127.0.0.1:1`
//!    (a closed port). The price fetch fails *through* the proxy — there is
//!    no direct fallback — so the command completes with a null price (a
//!    failed fetch is not a command error; the UI shows "—").
//! 2. `price_request_reaches_the_socks5_stub`: a scripted SOCKS5 stub
//!    (tokio, test-local) on an ephemeral `127.0.0.1` port sees the price
//!    request — a CONNECT to `api.coingecko.com:443` with remote DNS
//!    (`socks5h`) — then closes the tunnel. The stub observing the CONNECT
//!    is the positive proof the outbound connection went through the proxy
//!    rather than direct.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use assert_cmd::Command;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// One CONNECT request the stub saw (`addr`: the domain for atyp 3, dotted
/// IPv4 for atyp 1).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Connect {
    atyp: u8,
    addr: String,
    port: u16,
}

/// A scripted SOCKS5 stub on an ephemeral `127.0.0.1` port: accepts one
/// connection, answers the greeting with no-auth, records the CONNECT
/// request, replies success, then closes the tunnel — the client gets a
/// transport error and the fetch fails; the wallet must NOT fall back to a
/// direct connection.
struct Stub {
    port: u16,
    thread: std::thread::JoinHandle<()>,
    seen: Arc<Mutex<Option<Connect>>>,
}

impl Stub {
    fn start() -> Self {
        let seen: Arc<Mutex<Option<Connect>>> = Arc::new(Mutex::new(None));
        let (tx, rx) = std::sync::mpsc::channel::<u16>();
        let seen_in = Arc::clone(&seen);
        let thread = std::thread::spawn(move || {
            // tokio via the workspace dep's unified features (rl-p2p pulls
            // net/time/io-util): no Cargo.toml change needed for a
            // test-local stub.
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .enable_time()
                .build()
                .expect("stub runtime");
            rt.block_on(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind stub");
                tx.send(listener.local_addr().expect("stub addr").port())
                    .expect("send port");
                let (mut stream, _) =
                    tokio::time::timeout(Duration::from_secs(120), listener.accept())
                        .await
                        .expect("no client connected within 120 s")
                        .expect("accept");
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                // Greeting: [5, nmethods=1, method=0 (no auth)].
                let mut g = [0u8; 3];
                stream.read_exact(&mut g).await.expect("read greeting");
                assert_eq!(g, [5, 1, 0], "unexpected SOCKS5 greeting {g:?}");
                stream.write_all(&[5, 0]).await.expect("write no-auth");
                // CONNECT request: [5, 1, rsv, atyp, <addr>, port BE].
                let mut head = [0u8; 4];
                stream
                    .read_exact(&mut head)
                    .await
                    .expect("read CONNECT head");
                assert_eq!(
                    (head[0], head[1]),
                    (5, 1),
                    "expected a CONNECT request, got {head:?}"
                );
                let connect = match head[3] {
                    3 => {
                        let len = stream.read_u8().await.expect("read domain len") as usize;
                        let mut dom = vec![0u8; len];
                        stream.read_exact(&mut dom).await.expect("read domain");
                        let port = stream.read_u16().await.expect("read port");
                        Connect {
                            atyp: 3,
                            addr: String::from_utf8(dom).expect("domain is utf8"),
                            port,
                        }
                    }
                    1 => {
                        let mut ip = [0u8; 4];
                        stream.read_exact(&mut ip).await.expect("read ipv4");
                        let port = stream.read_u16().await.expect("read port");
                        Connect {
                            atyp: 1,
                            addr: format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]),
                            port,
                        }
                    }
                    other => panic!("unexpected atyp {other}"),
                };
                *seen_in.lock().expect("record lock") = Some(connect.clone());
                // Success reply: [5, 0 (succeeded), 0 (rsv), atyp 1, 0.0.0.0:0].
                stream
                    .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
                    .await
                    .expect("write success");
                let _ = stream.shutdown().await; // tunnel closes: the fetch fails, never direct
            });
        });
        Self {
            port: rx.recv().expect("stub port"),
            thread,
            seen,
        }
    }

    /// The recorded CONNECT — panics (red test) when nothing arrived, i.e.
    /// the wallet did not route through the proxy.
    fn connect(&self) -> Connect {
        self.seen
            .lock()
            .expect("record lock")
            .clone()
            .expect("stub saw no CONNECT — did the wallet go direct?")
    }

    fn join(self) {
        self.thread.join().expect("stub thread");
    }
}

/// One `rl-cli` run with the global flags stripped of ambient state (the
/// e2e_assets convention).
fn cli(args: &[&str]) -> std::process::Output {
    let mut c = Command::cargo_bin("rl-cli").expect("rl-cli binary is built by cargo test");
    c.env_remove("RL_DATA_DIR");
    c.env_remove("RL_VAULT_PASSWORD");
    c.args(args);
    c.output().unwrap()
}

/// Fresh temp dir per test run (pid-stamped, wiped first).
fn fresh_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("rl-socks5-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// A local `create` (no network) so `price` has a wallet and reaches the
/// service fetch instead of erroring out on missing settings.
fn create_wallet(dir: &std::path::Path) {
    let out = cli(&[
        "--data-dir",
        &dir.to_string_lossy(),
        "--network",
        "regtest",
        "create",
        "--password",
        "So5!mVx2#jRt", // dummy (meets the P6-V09 rule); local-only test wallet
    ]);
    assert!(
        out.status.success(),
        "create failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The `price --json` object.
fn json_stdout(out: &std::process::Output) -> Value {
    let s = String::from_utf8_lossy(&out.stdout).to_string();
    serde_json::from_str(s.trim()).unwrap_or_else(|e| {
        panic!("strict --json stdout is not one JSON object: {e}\nstdout: {s:?}")
    })
}

#[test]
fn price_dead_proxy_never_direct() {
    let dir = fresh_dir("dead");
    create_wallet(&dir);
    let out = cli(&[
        "--data-dir",
        &dir.to_string_lossy(),
        "--network",
        "regtest",
        // Port 1 is closed: a honoured proxy fails here; a direct
        // connection would bypass it entirely.
        "--socks5",
        "socks5://127.0.0.1:1",
        "price",
        "--json",
    ]);
    // A failed price fetch is not a command error (the UI shows "—").
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert_eq!(v["ok"], true);
    assert!(
        v["price"].is_null(),
        "price must be null while the only path (the dead proxy) is down: {v}"
    );
}

#[test]
fn price_request_reaches_the_socks5_stub() {
    let dir = fresh_dir("stub");
    create_wallet(&dir);
    let stub = Stub::start();
    let out = cli(&[
        "--data-dir",
        &dir.to_string_lossy(),
        "--network",
        "regtest",
        "--socks5",
        &format!("socks5://127.0.0.1:{}", stub.port),
        "price",
        "--json",
    ]);
    // The stub saw the price request: a CONNECT for the CoinGecko endpoint
    // with remote DNS (`socks5` is normalised to `socks5h` by rl-services).
    let c = stub.connect();
    assert_eq!(c.atyp, 3, "remote DNS expected (socks5h): {c:?}");
    assert_eq!(
        c.addr, "api.coingecko.com",
        "the price request must arrive at the proxy: {c:?}"
    );
    assert_eq!(c.port, 443, "the price request must target :443: {c:?}");
    // The tunnel closed without serving the fetch → null price, exit 0.
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    assert!(v["price"].is_null(), "the stub serves no HTTP: {v}");
    stub.join();
}
