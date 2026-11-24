//! P3-W1 wire audit — capture: raw inbound p2p frames from real nodes,
//! written to `test-vectors/wire/{regtest,mainnet}/<command>-<n>.hex` so
//! `wire_vectors.rs` can validate them without a live node.
//!
//! Gating (G0 bans new ignore attributes — these are plain tests that skip with a
//! printed reason when their precondition is unmet): both are manual-only.
//! Without its opt-in variable each prints `NOT-RUN: <test>: …` past libtest's
//! capture and returns, so a plain `cargo test` and the gates' per-binary
//! summary show it as not run, never as passed (P6-V42, finding 070 item 5).
//! - `regtest_wire_capture` runs only when `RL_WIRE_CAPTURE=1` AND
//!   `tools/regtest/regtest-env.json` (or `$RAPTOR_LITE_ENV_JSON`) exists. It
//!   re-captures (deletes and rewrites the regtest corpus), so it must stay out
//!   of a plain `cargo test` with the harness up — that would rewrite the
//!   locked corpus and break LOCK.sha256.
//! - `mainnet_wire_capture` runs only when `RL_WIRE_MAINNET=1`. It talks to
//!   two explorer-listed smartnodes on port 10226 (network rule), read-only:
//!   handshake, `getheaders`, `getsporks`, `mempool` (bloom peers only), no
//!   `tx`, no `filterload`.
//!
//! Evidence principle: an encode/decode pair only agrees with itself — these
//! files are the node's bytes, not ours.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

/// P6-V42 (finding 070 item 5): an early return's marker goes straight to
/// stderr, past libtest's output capture, so a plain `cargo test` shows what
/// did not run (`eprintln!` output of a passing test is swallowed).
macro_rules! early_return {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), $($arg)*);
    }};
}

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value as Json, json};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};

use rl_p2p::cmd::Command as P2PCommand;
use rl_p2p::discovery::InvType;
use rl_p2p::framing::{Frame, HEADER_SIZE};
use rl_p2p::mn::GetMnListD;
use rl_p2p::payload::Payload;
use rl_p2p::peer::handshake::{
    PeerInfo, decode_version, mn_auth_challenge, new_nonce, version_payload,
};
use rl_p2p::session::{Address, CService};
use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::hash::Hash256;
use rl_primitives::network::Params;

const NODE_NETWORK: u64 = 0x01;
const NODE_BLOOM: u64 = 0x04;
/// Raptoreum `INIT_PROTO_VERSION` (clientversion.h @458a069).
const PROTOCOL_VERSION: i32 = 70_220;
/// Core `CBlockLocator` serializes a leading `int32 nVersion` (the stream
/// protocol version) before `vHave` — primitives/block.h:120.
const PING_NONCE: u64 = 0xdead_beef_cafe_0001;
const INV_TX: u32 = 1;
const INV_FILTERED_BLOCK: u32 = 3;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .expect("repo root")
}

fn env_json_path() -> PathBuf {
    std::env::var("RAPTOR_LITE_ENV_JSON")
        .map(PathBuf::from)
        .unwrap_or_else(|_| repo_root().join("tools/regtest/regtest-env.json"))
}

fn wire_dir(source: &str) -> PathBuf {
    let d = repo_root().join("test-vectors/wire").join(source);
    std::fs::create_dir_all(&d).expect("mkdir wire dir");
    d
}

fn to_hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push_str(&format!("{x:02x}"));
    }
    s
}

/// One JSON-RPC call over `curl` (pattern: crates/rl-spv/tests/scan_regtest.rs).
fn rpc(port: u16, user: &str, pass: &str, method: &str, params: &[Json]) -> Result<Json, String> {
    let body = json!({ "jsonrpc": "1.0", "id": 1, "method": method, "params": params }).to_string();
    let out = Command::new("curl")
        .args(["-sS", "--max-time", "120"])
        .args(["--user", &format!("{user}:{pass}")])
        .args(["-H", "Content-Type: application/json"])
        .args(["-d", &body, &format!("http://127.0.0.1:{port}/")])
        .output()
        .map_err(|e| format!("spawn curl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "curl failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let v: Json =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("parse rpc reply: {e}"))?;
    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
        return Err(format!("{method} rpc error: {err}"));
    }
    Ok(v["result"].clone())
}

#[derive(Clone)]
struct Node {
    idx: usize,
    p2p_port: u16,
}

fn load_env() -> Result<(Vec<Node>, Json, u64), String> {
    let text = std::fs::read_to_string(env_json_path())
        .map_err(|e| format!("no regtest env ({:?}): {e}", env_json_path()))?;
    let v: Json = serde_json::from_str(&text).map_err(|e| format!("bad env json: {e}"))?;
    let mut nodes = Vec::new();
    for n in v["nodes"].as_array().ok_or("env json: no nodes")? {
        nodes.push(Node {
            idx: n["idx"].as_u64().unwrap_or(0) as usize,
            p2p_port: n["p2p_port"].as_u64().ok_or("env json: p2p_port")? as u16,
        });
    }
    nodes.sort_by_key(|n| n.idx);
    let mocktime = v["mocktime"].as_u64().ok_or("env json: no mocktime")?;
    Ok((nodes, v, mocktime))
}

struct Conn {
    stream: TcpStream,
    counters: BTreeMap<String, usize>,
    dir: PathBuf,
    /// Every frame seen, by command (for the manifest).
    seen: BTreeMap<String, usize>,
    /// CLSIG/ISLOCK/ISDLOCK inv items seen inside `inv` frames. Core announces
    /// quorum finality as inv items AND serves the lock frames on GETDATA
    /// (net_processing.cpp:1862/:1870; protocol.cpp:282-286) — an inv item is an
    /// unverified hash; a wallet must getdata + verify the BLS signature.
    lock_inv_items: usize,
}

impl Conn {
    fn save(&mut self, frame: &Frame) {
        let name = frame.command.as_str();
        let n = self.counters.get(name).copied().unwrap_or(0);
        if n < 8 {
            let path = self.dir.join(format!("{name}-{n}.hex"));
            std::fs::write(&path, format!("{}\n", to_hex(&frame.payload))).expect("write hex");
            self.counters.insert(name.to_string(), n + 1);
            println!(
                "  captured {name}-{n} ({} bytes) -> {}",
                frame.payload.len(),
                path.display()
            );
        }
        *self.seen.entry(name.to_string()).or_insert(0) += 1;
        if name == "inv" {
            let cmd = P2PCommand::new(name).expect("inv cmd");
            if let Ok(Payload::Inv(list)) = Payload::decode(&cmd, &frame.payload) {
                self.lock_inv_items += list
                    .iter()
                    .filter(|i| {
                        matches!(
                            i.inv_type,
                            InvType::Clsig | InvType::IsLock | InvType::IsdLock
                        )
                    })
                    .count();
            }
        }
    }

    fn read_frame(&mut self) -> Result<Option<Frame>, String> {
        let mut header = [0u8; HEADER_SIZE];
        match self.stream.read_exact(&mut header) {
            Ok(()) => {}
            Err(_) => return Ok(None), // timeout / closed
        }
        let len = u32::from_le_bytes([header[16], header[17], header[18], header[19]]) as usize;
        let mut buf = vec![0u8; len];
        self.stream
            .read_exact(&mut buf)
            .map_err(|e| format!("read payload: {e}"))?;
        let mut full = header.to_vec();
        full.extend_from_slice(&buf);
        Frame::decode(&full)
            .map(Some)
            .map_err(|e| format!("frame decode: {e}"))
    }

    /// Drain frames for `timeout`; save each. Returns the first frame whose
    /// command is in `want` (also saved), or None.
    fn wait_for(&mut self, want: &[&str], timeout: Duration) -> Result<Option<Frame>, String> {
        let start = std::time::Instant::now();
        while start.elapsed() < timeout {
            let frame = match self.read_frame()? {
                Some(f) => f,
                None => continue,
            };
            if want.contains(&frame.command.as_str()) {
                self.save(&frame);
                return Ok(Some(frame));
            }
            self.save(&frame);
        }
        Ok(None)
    }

    fn send(&mut self, magic: [u8; 4], command: &str, payload: &[u8]) -> Result<(), String> {
        let cmd = P2PCommand::new(command).map_err(|e| format!("bad command {command}: {e}"))?;
        let frame = Frame::new(magic, cmd, payload.to_vec()).map_err(|e| format!("frame: {e}"))?;
        let bytes = frame.encode();
        self.stream
            .write_all(&bytes)
            .map_err(|e| format!("write: {e}"))
    }
}

use std::io::{Read, Write};

fn service(ip: [u8; 16], port: u16) -> CService {
    CService { ip, port }
}

fn zero_addr() -> Address {
    Address {
        timestamp: 0,
        services: 0,
        service: service([0; 16], 0),
    }
}

fn parse_endpoint(host: &str, port: u16) -> CService {
    if let Ok(v4) = host.parse::<Ipv4Addr>() {
        let o = v4.octets();
        let mut ip = [0u8; 16];
        ip[10] = 0xff;
        ip[11] = 0xff;
        ip[12..16].copy_from_slice(&[o[0], o[1], o[2], o[3]]);
        return service(ip, port);
    }
    let mut ip = [0u8; 16];
    if let Ok(v6) = host.parse::<std::net::Ipv6Addr>() {
        ip.copy_from_slice(&v6.octets());
    }
    service(ip, port)
}

/// Send our `version`, read the peer's, verify it decodes, send `verack`.
/// Returns the raw peer-version payload plus decoded info + our nonce.
fn handshake(
    stream: &mut TcpStream,
    magic: [u8; 4],
    peer_endpoint: CService,
) -> Result<(Vec<u8>, PeerInfo, u64), String> {
    let nonce = new_nonce();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64;
    let ua = "raptor-lite/0.0.0-wire-audit";
    let challenge = mn_auth_challenge(nonce, now, ua);
    let peer_addr = Address {
        timestamp: now as u32,
        services: NODE_NETWORK | NODE_BLOOM,
        service: peer_endpoint,
    };
    let payload = version_payload(
        PROTOCOL_VERSION,
        NODE_NETWORK | NODE_BLOOM,
        now,
        &zero_addr(),
        &peer_addr,
        nonce,
        ua,
        0,
        true, // relay: the capture emulates a bloom client AFTER filterload. With
        // relay=false the peer sets fRelayTxes=false and never sends us
        // inv/addr relay (net_processing.cpp:4540 — see ERRATA, P3-B3-2:
        // "a non-relaying peer never receives inv announcements").
        // The real wallet's relay-false-until-filter policy is P3-B3-2's
        // own card scope, not this audit's.
        &challenge,
        false,
    );
    let cmd = P2PCommand::new("version").expect("version");
    let frame = Frame::new(magic, cmd, payload).expect("frame");
    let bytes = frame.encode();
    stream
        .write_all(&bytes)
        .map_err(|e| format!("send version: {e}"))?;

    let mut header = [0u8; HEADER_SIZE];
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .map_err(|e| format!("timeout opt: {e}"))?;
    stream
        .read_exact(&mut header)
        .map_err(|e| format!("read version header: {e}"))?;
    let len = u32::from_le_bytes([header[16], header[17], header[18], header[19]]) as usize;
    let mut buf = vec![0u8; len];
    stream
        .read_exact(&mut buf)
        .map_err(|e| format!("read version payload: {e}"))?;
    let mut full = header.to_vec();
    full.extend_from_slice(&buf);
    let f = Frame::decode(&full).map_err(|e| format!("peer version frame: {e}"))?;
    if f.command.as_str() != "version" {
        return Err(format!("first frame was {:?}, not version", f.command));
    }
    let info = decode_version(&f.payload).map_err(|e| format!("decode_version: {e}"))?;
    if info.nonce.is_none() || info.sub_version.is_none() {
        return Err("peer version lacks nonce/sub_version (26-byte addr form?)".into());
    }
    let verack = P2PCommand::new("verack").expect("verack");
    let vf = Frame::new(magic, verack, Vec::new()).expect("verack frame");
    stream
        .write_all(&vf.encode())
        .map_err(|e| format!("send verack: {e}"))?;
    Ok((f.payload, info, nonce))
}

fn connect(host: &str, port: u16) -> Result<TcpStream, String> {
    let ip: std::net::IpAddr = host.parse().map_err(|e| format!("bad ip {host}: {e}"))?;
    let s = TcpStream::connect_timeout(&SocketAddr::new(ip, port), Duration::from_secs(15))
        .map_err(|e| format!("connect {host}:{port}: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(20)))
        .map_err(|e| format!("timeout opt: {e}"))?;
    Ok(s)
}

#[test]
fn regtest_wire_capture() {
    if std::env::var("RL_WIRE_CAPTURE").as_deref() != Ok("1") {
        early_return!(
            "NOT-RUN: regtest_wire_capture: set RL_WIRE_CAPTURE=1 (re-captures the regtest corpus)"
        );
        return;
    }
    if !env_json_path().exists() {
        early_return!(
            "E2E-SKIP: regtest_wire_capture: no env at {:?} — run `cargo xtask regtest up`",
            env_json_path()
        );
        return;
    }
    let (nodes, env, _mocktime) = load_env().expect("load regtest env");
    let magic = Params::REGTEST.magic;
    let genesis = Params::REGTEST.genesis_hash;
    let dir = wire_dir("regtest");
    // fresh captures: clear old regtest corpus
    for f in std::fs::read_dir(&dir).expect("read wire dir") {
        let p = f.expect("dir entry").path();
        if p.extension().and_then(|e| e.to_str()) == Some("hex") {
            let _ = std::fs::remove_file(p);
        }
    }

    let faucet = env.get("faucet").cloned().expect("env: faucet");
    let frpc = |m: &str, p: &[Json]| -> Result<Json, String> {
        rpc(
            faucet["rpc_port"].as_u64().expect("faucet rpc_port") as u16,
            faucet["rpc_user"].as_str().unwrap_or_default(),
            faucet["rpc_password"].as_str().unwrap_or_default(),
            m,
            p,
        )
    };
    let smart = nodes
        .iter()
        .find(|n| {
            env["nodes"]
                .as_array()
                .and_then(|a| a.get(n.idx))
                .and_then(|n| n.get("role"))
                .and_then(|r| r.as_str())
                == Some("smartnode")
        })
        .expect("env: a smartnode role");

    let mut stream = connect("127.0.0.1", smart.p2p_port).expect("connect smartnode");
    let peer_endpoint = parse_endpoint("127.0.0.1", smart.p2p_port);
    let (peer_version_raw, info, _nonce) =
        handshake(&mut stream, magic, peer_endpoint).expect("handshake");
    let peer_info = json!({
        "version": info.version,
        "services": info.services,
        "sub_version": info.sub_version,
        "starting_height": info.starting_height,
        "nonce": info.nonce,
    });

    let mut conn = Conn {
        stream,
        counters: BTreeMap::new(),
        dir: dir.clone(),
        seen: BTreeMap::new(),
        lock_inv_items: 0,
    };
    // the peer's version is the first inbound frame
    let vf = Frame::new(
        magic,
        P2PCommand::new("version").expect("v"),
        peer_version_raw,
    )
    .expect("v frame");
    conn.save(&vf);

    // passive trickle (clsig/mnlistdiff/inv)
    std::thread::sleep(Duration::from_secs(5));
    while let Ok(Some(f)) = conn.read_frame() {
        conn.save(&f);
    }

    // 1. ping -> pong
    conn.send(magic, "ping", &PING_NONCE.to_le_bytes())
        .expect("ping");
    let pong = conn
        .wait_for(&["pong"], Duration::from_secs(15))
        .expect("pong wait");
    assert!(pong.is_some(), "no pong from real node");
    assert_eq!(
        &pong.unwrap().payload,
        &PING_NONCE.to_le_bytes(),
        "pong nonce mismatch"
    );

    // 2. getaddr -> addr
    conn.send(magic, "getaddr", &[]).expect("getaddr");
    conn.wait_for(&["addr"], Duration::from_secs(15))
        .expect("addr wait");

    // 3. getheaders — our codec form (leading nVersion per Core CBlockLocator)
    {
        let mut p = Vec::new();
        p.extend_from_slice(&(PROTOCOL_VERSION as u32).to_le_bytes());
        p.push(1u8); // compact count
        p.extend_from_slice(genesis.as_bytes());
        p.extend_from_slice(&[0u8; 32]); // hashStop
        conn.send(magic, "getheaders", &p).expect("getheaders");
    }
    let hdrs = conn
        .wait_for(&["headers"], Duration::from_secs(15))
        .expect("headers wait");
    assert!(
        hdrs.is_some(),
        "no headers reply to getheaders (nVersion form)"
    );

    // 3b. control: Bitcoin-style getheaders WITHOUT the nVersion word.
    // Core's locator reads the first int32 as nVersion, so this is garbage
    // to it — record whether it still replies (it shouldn't).
    {
        let mut p = Vec::new();
        p.push(1u8);
        p.extend_from_slice(genesis.as_bytes());
        p.extend_from_slice(&[0u8; 32]);
        conn.send(magic, "getheaders", &p)
            .expect("getheaders-no-nv");
    }
    let no_nv_reply = conn
        .wait_for(&["headers"], Duration::from_secs(8))
        .expect("no-nv wait");

    // 4. getdata unknown -> notfound
    let bogus: Vec<u8> = (0..32).map(|i| 0xa5 ^ i as u8).collect();
    {
        let mut p = Vec::new();
        p.push(1u8);
        p.extend_from_slice(&INV_TX.to_le_bytes());
        p.extend_from_slice(&bogus);
        conn.send(magic, "getdata", &p).expect("getdata");
    }
    conn.wait_for(&["notfound"], Duration::from_secs(15))
        .expect("notfound wait");

    // 5. duplicate version -> reject (BIP61: code 0x12 duplicate)
    let now2 = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64;
    let challenge2 = mn_auth_challenge(0x1111_1111_1111_1111, now2, "dup");
    let dup_from = Address {
        timestamp: now2 as u32,
        services: NODE_NETWORK | NODE_BLOOM,
        service: peer_endpoint,
    };
    let dup = version_payload(
        PROTOCOL_VERSION,
        NODE_NETWORK | NODE_BLOOM,
        now2,
        &zero_addr(),
        &dup_from,
        0x1111_1111_1111_1111,
        "dup",
        0,
        false,
        &challenge2,
        false,
    );
    conn.send(magic, "version", &dup).expect("dup version");
    let dup_rej = conn
        .wait_for(&["reject"], Duration::from_secs(15))
        .expect("dup reject wait");
    assert!(dup_rej.is_some(), "no reject for duplicate version");

    // 6. mempool (send-only; empty mempool may answer nothing)
    conn.send(magic, "mempool", &[]).expect("mempool");

    // 7. real tx via the harness `fund` verb (NOT raw sendtoaddress): under
    //    the mocked clock, inv relay is trickle-gated (nNextInvSend <
    //    current_time, net_processing.cpp:4523-4525) and only fires when the
    //    clock moves — sleeping does nothing. Advance the chain clock BEFORE
    //    funding so every hop in the relay path (faucet node -> smartnode ->
    //    us) already sees nNextInvSend < GetAdjustedTime() when the tx lands;
    //    `fund` itself also advances mocktime 3 s per poll while it waits
    //    for the IS lock. The funded tx comes back as `inv` + `tx`, not a
    //    raw `tx` (Raptoreum relays via inv: log "PushInventory -- inv: tx").
    let bump_out = Command::new("cargo")
        .args(["xtask", "regtest", "mocktime", "300"])
        .current_dir(repo_root())
        .output()
        .expect("spawn regtest mocktime (pre-fund)");
    println!(
        "regtest mocktime(pre-fund): {}",
        String::from_utf8_lossy(&bump_out.stdout)
    );
    assert!(
        bump_out.status.success(),
        "regtest mocktime (pre-fund) failed"
    );
    std::thread::sleep(Duration::from_secs(2)); // drain any trickle the bump releases
    // Re-ask now that the clock moved: the step-2 getaddr hit the trickle gate
    // while frozen; addr replies are only sent when now >= nNextInvSend.
    conn.send(magic, "getaddr", &[])
        .expect("getaddr (post-bump)");
    let _ = conn
        .wait_for(&["addr", "inv"], Duration::from_secs(10))
        .expect("drain read");
    let addr_a = frpc("getnewaddress", &[])
        .expect("getnewaddress")
        .as_str()
        .expect("address str")
        .to_string();
    let fund_out = Command::new("cargo")
        .args(["xtask", "regtest", "fund", &addr_a, "0.01"])
        .current_dir(repo_root())
        .output()
        .expect("spawn regtest fund");
    let fund_stdout = String::from_utf8_lossy(&fund_out.stdout).to_string();
    println!("regtest fund: {fund_stdout}");
    assert!(fund_out.status.success(), "regtest fund failed");
    let fund_txid = fund_stdout
        .split("fund ok txid=")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .expect("parse fund txid")
        .trim_end_matches(|c: char| !(c.is_ascii_digit() || c.is_ascii_lowercase()))
        .to_string();
    // Raptoreum Core relays new mempool txs via `inv` (log: "PushInventory --
    // inv: tx <txid>"), not raw `tx` frames like upstream Bitcoin: wait for
    // the announcement, then request the body with getdata.
    let fund_h = rl_primitives::hash::Hash256::from_display_hex(&fund_txid).expect("fund hash");
    let mut found_inv = false;
    let inv_cmd = P2PCommand::new("inv").expect("inv cmd");
    for _ in 0..10 {
        match conn
            .wait_for(&["inv"], Duration::from_secs(5))
            .expect("inv read")
        {
            Some(invf) => {
                let Ok(Payload::Inv(invs)) = Payload::decode(&inv_cmd, &invf.payload) else {
                    continue;
                };
                if invs
                    .iter()
                    .any(|i| i.inv_type == InvType::Tx && i.hash == fund_h)
                {
                    found_inv = true;
                    break;
                }
            }
            None => continue,
        }
    }
    // One honest attempt: if the announcement still does not arrive, record
    // it in the manifest and move on (operator rule: table completeness >
    // the last vector). The islock step below does not depend on the smart
    // node having relayed the inv — it double-spends the same funding vout.
    let tx_elicited = found_inv;
    let tx_frame_received = if found_inv {
        let mut p = Vec::new();
        p.push(1u8);
        p.extend_from_slice(&INV_TX.to_le_bytes());
        p.extend_from_slice(fund_h.as_bytes());
        conn.send(magic, "getdata", &p).expect("getdata funded tx");
        conn.wait_for(&["tx"], Duration::from_secs(20))
            .expect("tx wait")
            .is_some()
    } else {
        false
    };
    if !found_inv {
        println!(
            "tx: inv announcing funded tx {fund_txid} not elicited (trickle-gated relay under \
             mocked clock, net_processing.cpp:4523-4525) — recorded in manifest, moving on"
        );
    }

    // 8. islock: the funding tx is already IS-locked (that is what `fund`
    // waited for). Mine it, then advance the chain clock with the harness
    // `mocktime` verb — a real-time sleep does nothing under the mocked
    // clock — and double-spend the same input to force a quorum lock.
    let mine_out = Command::new("cargo")
        .args(["xtask", "regtest", "mine", "1"])
        .current_dir(repo_root())
        .output()
        .expect("spawn regtest mine");
    println!(
        "regtest mine: {}",
        String::from_utf8_lossy(&mine_out.stdout)
    );
    assert!(mine_out.status.success(), "regtest mine failed");
    let mt_out = Command::new("cargo")
        .args(["xtask", "regtest", "mocktime", "600"])
        .current_dir(repo_root())
        .output()
        .expect("spawn regtest mocktime");
    println!(
        "regtest mocktime: {}",
        String::from_utf8_lossy(&mt_out.stdout)
    );
    assert!(mt_out.status.success(), "regtest mocktime failed");
    std::thread::sleep(Duration::from_secs(2)); // real-time drain only; clock already advanced

    let need_lock = !conn.counters.contains_key("islock") && !conn.counters.contains_key("isdlock");
    if need_lock {
        let raw_fund = frpc("getrawtransaction", &[json!(fund_txid), json!(true)]).expect("getraw");
        let vouts = raw_fund["vout"].as_array().expect("vout array");
        let vout_idx = vouts
            .iter()
            .position(|v| {
                v["scriptPubKey"]["addresses"]
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(|a| a.as_str())
                    == Some(addr_a.as_str())
            })
            .unwrap_or(0);
        let pk_a = frpc("dumpprivkey", &[json!(addr_a)]).expect("dumpprivkey");
        // A single faucet node rejects the second spend with -26
        // txn-mempool-conflict before it reaches any mempool, so no quorum ever
        // sees both. Route the conflicting spend through a DIFFERENT node's
        // RPC: each spend lands in its own mempool first, the nodes relay the
        // conflict, and the quorum recovers an islock/isdlock for it.
        let alt = env
            .get("nodes")
            .and_then(|n| n.as_array())
            .and_then(|n| {
                n.iter().find(|n| {
                    n.get("idx").and_then(|i| i.as_u64())
                        != faucet.get("idx").and_then(|i| i.as_u64())
                })
            })
            .cloned()
            .expect("env: a non-faucet node");
        let arpc = |m: &str, p: &[Json]| -> Result<Json, String> {
            rpc(
                alt["rpc_port"].as_u64().expect("alt rpc_port") as u16,
                alt["rpc_user"].as_str().unwrap_or_default(),
                alt["rpc_password"].as_str().unwrap_or_default(),
                m,
                p,
            )
        };
        let mk_spent_hex = |dest: &str| -> String {
            let raw = frpc(
                "createrawtransaction",
                &[
                    json!([{"txid": fund_txid, "vout": vout_idx}]),
                    json!([{dest: 0.009}]),
                ],
            )
            .expect("createraw");
            let signed =
                frpc("signrawtransactionwithkey", &[json!(raw), json!([pk_a])]).expect("signraw");
            signed["hex"].as_str().expect("hex str").to_string()
        };
        let addr_b = frpc("getnewaddress", &[])
            .expect("addr b")
            .as_str()
            .expect("addr b str")
            .to_string();
        let addr_c = frpc("getnewaddress", &[])
            .expect("addr c")
            .as_str()
            .expect("addr c str")
            .to_string();
        let hex_b = mk_spent_hex(&addr_b);
        frpc("sendrawtransaction", &[json!(hex_b)]).expect("sendraw first spend");
        std::thread::sleep(Duration::from_secs(2));
        let hex_c = mk_spent_hex(&addr_c);
        // conflicting spend through the other node's RPC (see alt-node note);
        // if even that fails the lock cannot elicit — record and continue
        // (operator rule: table completeness beats the last vector)
        match arpc("sendrawtransaction", &[json!(hex_c)]) {
            Ok(_) => println!("second spend accepted by alt node — double-spend race live"),
            Err(e) => println!("second spend rejected by alt node: {e} — islock may not elicit"),
        }
    }
    let islock_seen = conn
        .wait_for(&["islock", "isdlock"], Duration::from_secs(20))
        .ok()
        .flatten()
        .is_some()
        || conn.lock_inv_items > 0;
    println!(
        "islock/isdlock observed: {islock_seen} (dedicated frame or {} lock-type inv item(s)){}",
        conn.lock_inv_items,
        if islock_seen {
            ""
        } else {
            " — recorded, moving on"
        }
    );

    // 10. filterload + getdata(filtered block 1) -> merkleblock
    {
        let data: Vec<u8> = (1..=16).collect();
        let mut p = Vec::new();
        p.push(data.len() as u8);
        p.extend_from_slice(&data);
        p.extend_from_slice(&3u32.to_le_bytes()); // nHashFuncs
        p.extend_from_slice(&7u32.to_le_bytes()); // nTweak
        p.push(1u8); // nFlags
        conn.send(magic, "filterload", &p).expect("filterload");
    }
    let bh1 = frpc("getblockhash", &[json!(1)]).expect("getblockhash 1");
    let h1 =
        rl_primitives::hash::Hash256::from_display_hex(bh1.as_str().expect("bh1 str")).expect("h1");
    {
        let mut p = Vec::new();
        p.push(1u8);
        p.extend_from_slice(&INV_FILTERED_BLOCK.to_le_bytes());
        p.extend_from_slice(h1.as_bytes());
        conn.send(magic, "getdata", &p).expect("getdata filtered");
    }
    conn.wait_for(&["merkleblock"], Duration::from_secs(15))
        .expect("merkleblock wait");

    // 11. getsporks -> spork frames
    conn.send(magic, "getsporks", &[]).expect("getsporks");
    conn.wait_for(&["spork"], Duration::from_secs(15))
        .expect("spork wait");

    // 12. getmnlistd (zero base = full list, Core protocol.cpp:62) -> mnlistdiff
    {
        let tip = frpc("getbestblockhash", &[])
            .expect("getbestblockhash")
            .as_str()
            .expect("tip str")
            .to_string();
        let req = GetMnListD {
            base_block_hash: Hash256::from_stored([0u8; 32]),
            block_hash: Hash256::from_display_hex(&tip).expect("tip hash"),
        };
        let mut e = Encoder::new();
        req.encode(&mut e).expect("getmnlistd encode");
        conn.send(magic, "getmnlistd", &e.finish())
            .expect("getmnlistd");
    }
    conn.wait_for(&["mnlistdiff"], Duration::from_secs(15))
        .expect("mnlistdiff wait");

    // 13. drain window for the chainlock broadcast of the block mined in step 8
    // (quorum commits a few seconds after the block lands).
    let _ = conn
        .wait_for(&["clsig"], Duration::from_secs(25))
        .expect("clsig drain");

    // 14. LAST: invalid tx (zero-prevout input parses as a coinbase ->
    // "bad-cb-length", code 0x10; the tx reject carries the tx hash). Core
    // scores it 100 DoS points and disconnects us, so it comes after every
    // other capture.
    {
        let mut p = Vec::new();
        p.extend_from_slice(&2u32.to_le_bytes()); // version
        p.push(1u8); // 1 input
        p.extend_from_slice(&[0u8; 32]); // prevout hash (null => coinbase)
        p.extend_from_slice(&0xffff_ffffu32.to_le_bytes());
        p.push(0u8); // empty scriptSig
        p.extend_from_slice(&0xffff_ffffu32.to_le_bytes());
        p.push(1u8); // 1 output
        p.extend_from_slice(&1u64.to_le_bytes()); // 1 sat
        p.push(25u8); // P2PKH script
        p.push(0x76);
        p.push(0xa9);
        p.push(0x14);
        p.extend_from_slice(&[0x42u8; 20]);
        p.push(0x88);
        p.push(0xac);
        p.extend_from_slice(&0u32.to_le_bytes()); // locktime
        conn.send(magic, "tx", &p).expect("invalid tx");
    }
    let _ = conn.wait_for(&["reject"], Duration::from_secs(5));

    // manifest
    let manifest = json!({
        "source": "regtest",
        "captured_at": SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_secs(),
        "smartnode": format!("127.0.0.1:{}", smart.p2p_port),
        "peer": peer_info,
        "ping_nonce": format!("{PING_NONCE:x}"),
        "bogus_hash": to_hex(&bogus),
        "fund_txid": fund_txid,
        "tx_elicited": tx_elicited,
        "tx_frame_received": tx_frame_received,
        "addr_elicited": conn.seen.get("addr").copied().unwrap_or(0) > 0,
        "islock_seen": islock_seen,
        "lock_inv_items": conn.lock_inv_items,
        "getheaders_no_nversion_replied": no_nv_reply.is_some(),
        "notes": "handshake carries relay=true (fRelayTxes; net_processing.cpp:4540 — \
                  without it no inv/addr ever reaches us). Inv relay is trickle-gated \
                  (nNextInvSend < GetAdjustedTime, net_processing.cpp:4523-4525), so mocktime \
                  is advanced via harness verbs before funding. tx inv absent when \
                  tx_elicited=false despite that; addr absent when addr_elicited=false. \
                  Quorum finality rides on inv items: CLSIG=29 / ISLOCK=30 / ISDLOCK=31 \
                  (counted in lock_inv_items) — Core has no GETDATA handler for those \
                  types, so the inv item is the announcement; a dedicated islock frame is \
                  optional. The islock step double-spends the funding vout, second spend \
                  routed through a non-faucet node RPC (faucet alone rejects it -26 \
                  txn-mempool-conflict).",
        "frames": conn.seen,
    });
    std::fs::write(dir.join("manifest.json"), manifest.to_string()).expect("manifest");
    println!(
        "regtest capture done: {} commands: {:?}",
        conn.seen.values().sum::<usize>(),
        conn.seen.keys().collect::<Vec<_>>()
    );
}

#[test]
fn mainnet_wire_capture() {
    if std::env::var("RL_WIRE_MAINNET").as_deref() != Ok("1") {
        early_return!(
            "NOT-RUN: mainnet_wire_capture: set RL_WIRE_MAINNET=1 (10226-only, read-only capture)"
        );
        return;
    }
    let magic = Params::MAINNET.magic;
    let dir = wire_dir("mainnet");
    for f in std::fs::read_dir(&dir).expect("read wire dir") {
        let p = f.expect("dir entry").path();
        if p.extension().and_then(|e| e.to_str()) == Some("hex") {
            let _ = std::fs::remove_file(p);
        }
    }

    // two smartnode peers from the explorer, 10226-only (network rule)
    let out = Command::new("curl")
        .args([
            "-sS",
            "-m",
            "30",
            "https://explorer.raptoreum.com/api/getsmartnodes",
        ])
        .output()
        .expect("spawn curl");
    assert!(out.status.success(), "curl getsmartnodes failed");
    let v: Json = serde_json::from_slice(&out.stdout).expect("parse getsmartnodes");
    let arr = if v.is_array() {
        v
    } else {
        v.get("result").cloned().unwrap_or(v)
    };
    let mut peers: Vec<(String, u16)> = Vec::new();
    for n in arr.as_array().expect("array of nodes") {
        let addr = n["address"]
            .as_str()
            .or_else(|| n["ip"].as_str())
            .unwrap_or_default();
        if let Some((host, port)) = addr.rsplit_once(':') {
            let port: u16 = port.parse().unwrap_or(0);
            let enabled = n.get("status").and_then(|s| s.as_str()) == Some("ENABLED");
            if port == 10226 && enabled {
                peers.push((host.to_string(), port));
            }
        }
    }
    peers.truncate(2);
    assert!(!peers.is_empty(), "no 10226 peers from getsmartnodes");

    // locator from the local mainnet node — READ-ONLY RPC (never stop/restart)
    let cookie = std::fs::read_to_string("/home/superinodez/.cache/raptor-lite/p0-04-node/.cookie")
        .expect("p0-04 cookie")
        .trim()
        .to_string();
    let p0rpc = |m: &str, p: &[Json]| -> Result<Json, String> {
        let out = Command::new("curl")
            .args(["-sS", "--max-time", "30"])
            .args(["--user", cookie.as_str()])
            .args(["-H", "Content-Type: application/json"])
            .args([
                "-d",
                &json!({ "jsonrpc": "1.0", "id": 1, "method": m, "params": p }).to_string(),
            ])
            .args(["http://127.0.0.1:18776/"])
            .output()
            .map_err(|e| format!("spawn curl: {e}"))?;
        let v: Json = serde_json::from_slice(&out.stdout).map_err(|e| format!("parse: {e}"))?;
        if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
            return Err(format!("{m} rpc error: {err}"));
        }
        Ok(v["result"].clone())
    };
    let tip: u64 = p0rpc("getblockchaininfo", &[]).expect("chaininfo")["blocks"]
        .as_u64()
        .expect("blocks");
    let bh = p0rpc("getblockhash", &[json!(tip - 5)]).expect("getblockhash tip-5");
    let locator = rl_primitives::hash::Hash256::from_display_hex(bh.as_str().expect("bh str"))
        .expect("locator");

    let mut ok_peers = 0usize;
    for (host, port) in peers.iter() {
        let mut stream = match connect(host, *port) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("  peer {host}:{port}: connect failed ({e}) — skipping");
                continue;
            }
        };
        let endpoint = parse_endpoint(host, *port);
        let (peer_version_raw, info, _nonce) =
            handshake(&mut stream, magic, endpoint).expect("handshake");
        ok_peers += 1;
        let mut conn = Conn {
            stream,
            counters: BTreeMap::new(),
            dir: dir.clone(),
            seen: BTreeMap::new(),
            lock_inv_items: 0,
        };
        let vf = Frame::new(
            magic,
            P2PCommand::new("version").expect("v"),
            peer_version_raw,
        )
        .expect("v frame");
        conn.save(&vf);

        // getheaders from tip-5: expect the last 5 headers
        {
            let mut p = Vec::new();
            p.extend_from_slice(&(PROTOCOL_VERSION as u32).to_le_bytes());
            p.push(1u8);
            p.extend_from_slice(locator.as_bytes());
            p.extend_from_slice(&[0u8; 32]);
            conn.send(magic, "getheaders", &p).expect("getheaders");
        }
        conn.wait_for(&["headers"], Duration::from_secs(20))
            .expect("headers wait");
        // spork map
        conn.send(magic, "getsporks", &[]).expect("getsporks");
        conn.wait_for(&["spork"], Duration::from_secs(15))
            .expect("spork wait");
        // mempool inv — only to bloom-advertising peers (Core disconnects others)
        if info.services & NODE_BLOOM != 0 {
            conn.send(magic, "mempool", &[]).expect("mempool");
        }
        // passive 3-minute capture for forms regtest doesn't make (legacy
        // islock, etc.)
        let deadline = std::time::Instant::now() + Duration::from_secs(180);
        while std::time::Instant::now() < deadline {
            match conn.read_frame() {
                Ok(Some(f)) => conn.save(&f),
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => {
                    eprintln!("  peer {host}: read error ({e}) — ending passive window early");
                    break;
                }
            }
        }
        println!("mainnet peer {host}:{port} done: {:?}", conn.seen);
        drop(conn);
    }
    assert!(ok_peers > 0, "no mainnet peer could be reached");

    let manifest = json!({
        "source": "mainnet",
        "captured_at": SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_secs(),
        "peers": peers.iter().map(|(h, p)| format!("{h}:{p}")).collect::<Vec<_>>(),
        "locator_tip_minus_5": locator.to_display_hex(),
        "local_tip": tip,
    });
    std::fs::write(dir.join("manifest.json"), manifest.to_string()).expect("manifest");
    println!("mainnet capture done");
}
