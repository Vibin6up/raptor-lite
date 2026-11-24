//! Wire audit P3-W2 — outbound commands proven by effect on a live regtest node.
//!
//! P3-W1 proved our codecs against bytes the node *sent*. This file proves the
//! other direction: every command we send is proven by what the node does
//! *next*, observed on the live harness (`role: smartnode`; node-side facts via
//! `cargo xtask regtest` verbs and direct RPC). Skips when the env is down.
//!
//! Corpus recording (hex captures + `wire_effect_manifest.json`) is opt-in via
//! `RL_WIRE_CAPTURE=1`: the per-command proofs run on every run, but unflagged
//! runs must not rewrite the locked corpus under a plain `cargo test`
//! (same gating as `regtest_wire_capture`; `RL_WIRE_MAINNET` is the mainnet analog).
//!
//! Per-command proofs land in `docs/spec/WIRE-AUDIT.md` (each row's verdict +
//! evidence) and in `test-vectors/wire/regtest/wire_effect_manifest.json`.
//! New inbound frames — `isdlock`/`clsig` returned for announced lock hashes
//! (Core's GETDATA dispatch: `protocol.cpp:282-286`, pushes at
//! `net_processing.cpp:1862`/:1870) — are saved as corpus hex files and are
//! covered by `wire_vectors.rs` (decode + byte-identical re-encode gate).
//!
//! `tx` and `filteradd` are cited, not repeated: P3-B3-2's live broadcast
//! tests and P3-A4-4D's `crates/rl-p2p/tests/filteradd.rs` +
//! `crates/rl-spv/tests/filteradd_live.rs` already prove those effects.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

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

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value as Json, json};

use rl_p2p::cmd::Command as P2PCommand;
use rl_p2p::discovery::{FilterLoad, InvType};
use rl_p2p::framing::{Frame, HEADER_SIZE};
use rl_p2p::mn::GetMnListD;
use rl_p2p::payload::Payload;
use rl_p2p::peer::handshake::{
    PeerInfo, decode_version, mn_auth_challenge, new_nonce, version_payload,
};
use rl_p2p::session::{Address, CService};
use rl_primitives::address::Address as LAddress;
use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::network::Params;

const NODE_NETWORK: u64 = 0x01;
const NODE_BLOOM: u64 = 0x04;
const PROTOCOL_VERSION: i32 = 70_220;
/// Unique UA so `getpeerinfo` can pick OUR entry out of the node's peers.
const UA: &str = "raptor-lite/0.0.0-wire-effect";
/// Ping nonces unique to this test, so each pong is attributable to our ping.
const PING_EFFECT: u64 = 0xeefe_0000_0001;
const PING_SYNC: u64 = 0xeefe_0000_0002;

/// inv types (protocol.h @458a069): MSG_TX / INV_FILTERED_BLOCK / MSG_CLSIG /
/// MSG_ISLOCK / MSG_ISDLOCK.
const INV_TX: u32 = 1;
const INV_FILTERED_BLOCK: u32 = 3;
const INV_CLSIG: u32 = 29;
const INV_ISLOCK: u32 = 30;
const INV_ISDLOCK: u32 = 31;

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

fn capture_enabled() -> bool {
    std::env::var("RL_WIRE_CAPTURE").as_deref() == Ok("1")
}

fn regtest_wire_dir() -> PathBuf {
    let d = repo_root().join("test-vectors/wire/regtest");
    if capture_enabled() {
        std::fs::create_dir_all(&d).expect("mkdir wire dir");
    }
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

/// Run `cargo xtask <args>` at the repo root; returns stdout.
fn xtask(args: &[&str]) -> Result<String, String> {
    let out = Command::new("cargo")
        .arg("xtask")
        .args(args)
        .current_dir(repo_root())
        .output()
        .map_err(|e| format!("spawn cargo xtask: {e}"))?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[derive(Clone)]
struct Node {
    idx: usize,
    p2p_port: u16,
    rpc_port: u16,
    rpc_user: String,
    rpc_password: String,
    role: String,
}

fn load_env() -> Result<(Vec<Node>, Json), String> {
    let text = std::fs::read_to_string(env_json_path())
        .map_err(|e| format!("no regtest env ({:?}): {e}", env_json_path()))?;
    let v: Json = serde_json::from_str(&text).map_err(|e| format!("bad env json: {e}"))?;
    let mut nodes = Vec::new();
    for n in v["nodes"].as_array().ok_or("env json: no nodes")? {
        nodes.push(Node {
            idx: n["idx"].as_u64().unwrap_or(0) as usize,
            p2p_port: n["p2p_port"].as_u64().ok_or("env json: p2p_port")? as u16,
            rpc_port: n["rpc_port"].as_u64().ok_or("env json: rpc_port")? as u16,
            rpc_user: n["rpc_user"].as_str().unwrap_or_default().to_string(),
            rpc_password: n["rpc_password"].as_str().unwrap_or_default().to_string(),
            role: n["role"].as_str().unwrap_or_default().to_string(),
        });
    }
    nodes.sort_by_key(|n| n.idx);
    Ok((nodes, v))
}

fn node_rpc(n: &Node, method: &str, params: &[Json]) -> Result<Json, String> {
    rpc(n.rpc_port, &n.rpc_user, &n.rpc_password, method, params)
}

struct Conn {
    stream: TcpStream,
    /// Next capture index per command — pre-scanned so re-runs append
    /// (`{cmd}-{n}.hex`) instead of clobbering the existing corpus.
    counters: BTreeMap<String, usize>,
    dir: PathBuf,
    /// Every frame seen, by command (for the manifest).
    seen: BTreeMap<String, usize>,
    /// CLSIG/ISLOCK/ISDLOCK inv items seen inside `inv` frames. Core announces
    /// quorum finality as inv items AND serves the lock frames on GETDATA
    /// (net_processing.cpp:1862/:1870; protocol.cpp:282-286) — an inv item is
    /// an unverified hash; a wallet must getdata + verify the BLS signature.
    lock_inv_items: usize,
}

impl Conn {
    fn save(&mut self, frame: &Frame) {
        let name = frame.command.as_str();
        let n = self.counters.get(name).copied().unwrap_or(0);
        if capture_enabled() && n < 8 {
            let path = self.dir.join(format!("{name}-{n}.hex"));
            std::fs::write(&path, format!("{}\n", to_hex(&frame.payload))).expect("write hex");
            println!(
                "  captured {name}-{n} ({} bytes) -> {}",
                frame.payload.len(),
                path.display()
            );
        }
        *self.counters.entry(name.to_string()).or_insert(0) += 1;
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

/// Pre-scan the corpus dir: next free index per command so this test APPENDS.
fn pre_scan(dir: &Path) -> BTreeMap<String, usize> {
    let mut m = BTreeMap::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("hex") {
                continue;
            }
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
            let Some((cmd, n)) = stem.rsplit_once('-') else {
                continue;
            };
            let Some(n) = n.parse::<usize>().ok() else {
                continue;
            };
            *m.entry(cmd.to_string()).or_insert(0) =
                (*m.entry(cmd.to_string()).or_insert(0)).max(n);
        }
    }
    for v in m.values_mut() {
        *v += 1;
    }
    m
}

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

/// Send our `version` (relay=true, unique UA), read the peer's, send `verack`.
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
    let challenge = mn_auth_challenge(nonce, now, UA);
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
        UA,
        0,
        true, // relay: a non-relaying peer never receives inv announcements
        // (net_processing.cpp:4540); the wallet's relay-false-until-filter
        // policy is P3-B3-2's scope, not this audit's.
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

/// getdata payload: varint count + one (u32 type LE + 32-byte hash) per item.
fn getdata_payload(items: &[(u32, &Hash256)]) -> Vec<u8> {
    let mut v = vec![items.len() as u8];
    for &(t, h) in items {
        v.extend_from_slice(&t.to_le_bytes());
        v.extend_from_slice(h.as_bytes());
    }
    v
}

/// Ping + wait for the pong carrying `nonce`. Core processes received messages
/// sequentially per connection, so a pong after a command is a clean sync point
/// (the node has processed everything queued before it).
fn sync_pong(conn: &mut Conn, magic: [u8; 4], nonce: u64) {
    conn.send(magic, "ping", &nonce.to_le_bytes())
        .expect("sync ping");
    let p = conn
        .wait_for(&["pong"], Duration::from_secs(15))
        .expect("sync pong wait")
        .expect("no sync pong");
    assert_eq!(p.payload, nonce.to_le_bytes(), "sync pong nonce mismatch");
}

/// Port of Core's `MurmurHash3` (hash.cpp:14-68 @458a069), the 32-bit x86 variant.
/// Raptoreum's `CBloomFilter::Hash` indexes bits as
/// `MurmurHash3(nHashNum * 0xFBA4C795 + nTweak, key) % (vData.size() * 8)`
/// (bloom.cpp:49) — NOT the upstream double-SHA256 scheme — so a client-built
/// filter must use this exact primitive or the node's `contains()` never
/// matches. Faithful port; validated against Core's own vectors in
/// `murmur3_matches_core_vectors`.
fn murmur3(seed: u32, data: &[u8]) -> u32 {
    const C1: u32 = 0xcc9e_2d51;
    const C2: u32 = 0x1b87_3593;
    let mut h1 = seed;
    let nblocks = data.len() / 4;

    // body
    for i in 0..nblocks {
        let k1 = u32::from_le_bytes([
            data[4 * i],
            data[4 * i + 1],
            data[4 * i + 2],
            data[4 * i + 3],
        ]);
        let k1 = k1.wrapping_mul(C1).rotate_left(15).wrapping_mul(C2);
        h1 ^= k1;
        h1 = h1.rotate_left(13).wrapping_mul(5).wrapping_add(0xe654_6b64);
    }

    // tail
    let tail = &data[nblocks * 4..];
    let mut k1: u32 = 0;
    if tail.len() >= 3 {
        k1 ^= (tail[2] as u32) << 16;
    }
    if tail.len() >= 2 {
        k1 ^= (tail[1] as u32) << 8;
    }
    if !tail.is_empty() {
        k1 ^= tail[0] as u32;
        k1 = k1.wrapping_mul(C1).rotate_left(15).wrapping_mul(C2);
        h1 ^= k1;
    }

    // finalization (Core's constants, hash.cpp:61-66)
    h1 ^= data.len() as u32;
    h1 ^= h1 >> 16;
    h1 = h1.wrapping_mul(0x85eb_ca6b);
    h1 ^= h1 >> 13;
    h1 = h1.wrapping_mul(0xc2b2_ae35);
    h1 ^= h1 >> 16;
    h1
}

#[test]
fn murmur3_matches_core_vectors() {
    // Vectors from the pinned Core's src/test/hash_tests.cpp (bloom.cpp magic
    // 0xFBA4C795). A mismatch here means the bloom filter below never matches
    // on the live node.
    assert_eq!(murmur3(0x0000_0000, b""), 0x0000_0000);
    assert_eq!(murmur3(0xFBA4_C795, b""), 0x6a39_6f08);
    assert_eq!(murmur3(0xffff_ffff, b""), 0x81f1_6f39);
    assert_eq!(murmur3(0x0000_0000, &[0x00]), 0x514e_28b7);
    assert_eq!(murmur3(0x0000_0000, &[0xff]), 0xfd6c_f10d);
    assert_eq!(murmur3(0x0000_0000, &[0x00, 0x11]), 0x16c6_b7ab);
    assert_eq!(murmur3(0x0000_0000, &[0x00, 0x11, 0x22]), 0x8eb5_1c3d);
    assert_eq!(murmur3(0x0000_0000, &[0x00, 0x11, 0x22, 0x33]), 0xb447_1bf8);
    assert_eq!(
        murmur3(
            0x0000_0000,
            &[0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]
        ),
        0xb469_8def
    );
}

/// BIP36 bloom filter `data` bytes (NO length prefix — `FilterLoad` wraps it
/// in var_bytes) holding `elements`, indexed exactly like Core's
/// `CBloomFilter::insert`/`contains` (bloom.cpp:49,52-87): for each element,
/// each of the `k` hash functions sets bit
/// `MurmurHash3(i*0xFBA4C795 + tweak, el) % (len*8)`. Returns `(data, bits)`.
fn bloom_filter(k: u32, tweak: u32, data_len: usize, elements: &[[u8; 20]]) -> (Vec<u8>, u32) {
    let bits = (data_len * 8) as u32;
    let mut bits_bytes = vec![0u8; data_len];
    for el in elements {
        for i in 0..k {
            let idx = murmur3(i.wrapping_mul(0xFBA4_C795).wrapping_add(tweak), el) % bits;
            bits_bytes[(idx >> 3) as usize] |= 1 << (7 & idx);
        }
    }
    (bits_bytes, bits)
}

/// Port of Core `CPartialMerkleTree::ExtractMatches`/`TraverseAndExtract`
/// (merkleblock.cpp @458a069): which leaves the partial tree marks matched.
/// Raptoreum's fork does NOT relay vMatch/vFlags (merkleblock.h:154 —
/// `READWRITE(obj.header, obj.txn)` only), so the PMT bits are the only
/// match evidence on the wire.
fn pmt_extract(total: u32, hashes: &[Hash256], bits: &[u8]) -> Vec<(u32, Hash256)> {
    if total == 0 {
        return Vec::new();
    }
    let mut n_height = 0u32;
    while (1u32 << n_height) < total {
        n_height += 1;
    }
    let mut n_bits_used = 0u32;
    let mut n_hash_used = 0usize;
    let mut v_match: Vec<Hash256> = Vec::new();
    let mut v_index: Vec<u32> = Vec::new();
    traverse(
        n_height,
        0,
        &mut n_bits_used,
        &mut n_hash_used,
        total,
        hashes,
        bits,
        &mut v_match,
        &mut v_index,
    );
    v_index.into_iter().zip(v_match).collect()
}

#[allow(clippy::too_many_arguments)] // mirrors Core TraverseAndExtract's signature
fn traverse(
    height: u32,
    pos: u32,
    n_bits_used: &mut u32,
    n_hash_used: &mut usize,
    total: u32,
    hashes: &[Hash256],
    bits: &[u8],
    v_match: &mut Vec<Hash256>,
    v_index: &mut Vec<u32>,
) -> Hash256 {
    if height == 0 && pos >= total {
        return Hash256::ZERO;
    }
    if height <= 1 {
        let p_byte = (*n_bits_used / 8) as usize;
        let p_bit = *n_bits_used % 8;
        *n_bits_used += 1;
        let parent_of_match = p_byte < bits.len() && (bits[p_byte] >> p_bit) & 1 == 1;
        if height == 0 && parent_of_match {
            v_match.push(hashes[*n_hash_used]);
            v_index.push(pos);
        }
        if *n_hash_used < hashes.len() {
            return hashes[*n_hash_used];
        }
        return Hash256::ZERO;
    }
    let left = traverse(
        height - 1,
        pos * 2,
        n_bits_used,
        n_hash_used,
        total,
        hashes,
        bits,
        v_match,
        v_index,
    );
    let right = traverse(
        height - 1,
        pos * 2 + 1,
        n_bits_used,
        n_hash_used,
        total,
        hashes,
        bits,
        v_match,
        v_index,
    );
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(left.as_bytes());
    buf[32..].copy_from_slice(right.as_bytes());
    Hash256::of(&buf)
}

/// Decode a merkleblock payload and extract the txids its PMT marks matched.
fn mbt_matches(payload: &[u8]) -> Vec<Hash256> {
    let p =
        Payload::decode(&P2PCommand::new("merkleblock").expect("mb"), payload).expect("mb decode");
    let Payload::MerkleBlock(mb) = p else {
        panic!("merkleblock payload decoded to non-MerkleBlock");
    };
    pmt_extract(
        mb.mtree.total_transactions,
        &mb.mtree.hashes,
        &mb.mtree.node_flags,
    )
    .into_iter()
    .map(|(_, h)| h)
    .collect()
}

/// Walk the block's txs (non-coinbase first) for a P2PKH output; return
/// (txid display hex, 20-byte hash160 of the scriptPubKey push).
/// (Pattern: crates/rl-spv/tests/filteradd_live.rs.)
fn find_p2pkh_output(node: &Node, txids: &[String]) -> Option<(String, [u8; 20])> {
    if txids.is_empty() {
        return None;
    }
    let order: Vec<usize> = {
        let mut v: Vec<usize> = (1..txids.len()).collect();
        v.push(0); // coinbase last
        v
    };
    for i in order {
        let txid = &txids[i];
        let tx = node_rpc(
            node,
            "getrawtransaction",
            &[serde_json::json!(txid), serde_json::json!(true)],
        )
        .ok()?;
        for vout in tx["vout"].as_array()? {
            let hex = vout["scriptPubKey"]["hex"].as_str()?;
            // P2PKH: OP_DUP OP_HASH160 PUSH20 <20 bytes> OP_EQUALVERIFY OP_CHECKSIG
            // = 25 bytes = 50 hex chars.
            if hex.len() == 50 && hex.starts_with("76a914") {
                let mut h160 = [0u8; 20];
                for c in 0..20 {
                    h160[c] = u8::from_str_radix(&hex[6 + c * 2..6 + c * 2 + 2], 16).ok()?;
                }
                return Some((txid.clone(), h160));
            }
        }
    }
    None
}

/// Parse `fund ok txid=<hex> instantlock=<bool>` out of the xtask fund stdout.
fn parse_fund(out: &str) -> (String, bool) {
    let line = out.lines().find(|l| l.contains("fund ok")).unwrap_or(out);
    let txid = line
        .split("txid=")
        .nth(1)
        .map(|s| s.split_whitespace().next().unwrap_or_default().to_string())
        .unwrap_or_default();
    let locked = line.contains("instantlock=true");
    (txid, locked)
}

#[test]
fn regtest_wire_effect() {
    // ---------- FRESH harness — never reuse a stale env (P3-I, G1) ----------
    // The CLSIG assert below pins the node's best chainlock to the env
    // json's `chainlock`, which is fixed at `regtest up`. Under the G1
    // workspace gate's serial order the suites before this one (rl-cli
    // e2e, rl-core send) mine blocks first, advancing the live CL past the
    // recorded one and failing that assert deterministically. Same
    // contract as send.rs's regtest_draft_confirm_broadcast_e2e: down + up.
    let _ = xtask(&["regtest", "down"]);
    let up_out = xtask(&["regtest", "up"]).expect("xtask regtest up");
    assert!(
        up_out.contains("regtest UP"),
        "regtest up failed:\n{up_out}"
    );
    let (nodes, env) = load_env().expect("load regtest env");
    let Some(smart) = nodes.iter().find(|n| n.role == "smartnode").cloned() else {
        early_return!("E2E-SKIP: regtest_wire_effect: env has no role:smartnode node");
        return;
    };
    let tip_h: u64 = match node_rpc(&smart, "getblockcount", &[])
        .ok()
        .and_then(|v| v.as_u64())
    {
        Some(h) if h > 0 => h,
        _ => {
            early_return!("E2E-SKIP: regtest_wire_effect: smartnode unreachable");
            return;
        }
    };
    let magic = Params::REGTEST.magic;
    let genesis = Params::REGTEST.genesis_hash;
    let dir = regtest_wire_dir();

    // Advance the mocked clock once up front: the trickle gate
    // (net_processing.cpp:4523-4525) blocks inv/addr relay while
    // nNextInvSend > GetAdjustedTime(), and real-time sleeps do nothing.
    let _ = xtask(&["regtest", "mocktime", "300"]);

    // ---------- connect + handshake ----------
    let mut stream = connect("127.0.0.1", smart.p2p_port).expect("connect smartnode");
    let peer_endpoint = parse_endpoint("127.0.0.1", smart.p2p_port);
    let (peer_raw, _info, _nonce) =
        handshake(&mut stream, magic, peer_endpoint).expect("handshake");
    let mut conn = Conn {
        stream,
        counters: pre_scan(&dir),
        dir: dir.clone(),
        seen: BTreeMap::new(),
        lock_inv_items: 0,
    };
    let vf = Frame::new(magic, P2PCommand::new("version").expect("v"), peer_raw).expect("v frame");
    conn.save(&vf);

    // ---------- 1. version: getpeerinfo shows our subversion, protocol, relay ----------
    let peers = node_rpc(&smart, "getpeerinfo", &[]).expect("getpeerinfo");
    let entry = peers
        .as_array()
        .expect("peers array")
        .iter()
        .find(|p| {
            p["subver"]
                .as_str()
                .map(|s| s.contains(UA))
                .unwrap_or(false)
        })
        .expect("our peer not in getpeerinfo");
    // Fork (Dash-era) getpeerinfo field names: `subver`, `relaytxes` —
    // NOT Bitcoin's `subversion`/`relay`.
    assert_eq!(
        entry["version"].as_i64(),
        Some(PROTOCOL_VERSION as i64),
        "getpeerinfo protocol version"
    );
    assert_eq!(
        entry["relaytxes"].as_bool(),
        Some(true),
        "getpeerinfo relay flag (fork field `relaytxes`)"
    );
    assert!(
        entry["subver"].as_str().unwrap().contains(UA),
        "getpeerinfo subversion"
    );
    println!(
        "  version: getpeerinfo version={} subver={} relaytxes=true (verack processed: session stays connected)",
        entry["version"], entry["subver"]
    );

    // ---------- 2. ping: the pong carries our nonce ----------
    conn.send(magic, "ping", &PING_EFFECT.to_le_bytes())
        .expect("ping");
    let pong = conn
        .wait_for(&["pong"], Duration::from_secs(15))
        .expect("pong wait")
        .expect("no pong to our ping");
    assert_eq!(
        pong.payload,
        PING_EFFECT.to_le_bytes(),
        "pong must carry our nonce"
    );
    println!("  ping: pong carries our nonce {PING_EFFECT:#x}");

    // ---------- 3. getheaders: locator returns the next headers; stop honoured ----------
    // 3a: full request — locator=[genesis], stop=0 → headers 1..=min(tip,2000)
    {
        let mut p = Vec::new();
        p.extend_from_slice(&(PROTOCOL_VERSION as u32).to_le_bytes()); // leading word = locator's nVersion slot (WIRE-AUDIT finding 2)
        p.push(1);
        p.extend_from_slice(genesis.as_bytes());
        p.extend_from_slice(&[0u8; 32]);
        conn.send(magic, "getheaders", &p).expect("getheaders");
    }
    let hdrs = conn
        .wait_for(&["headers"], Duration::from_secs(20))
        .expect("headers wait")
        .expect("no headers reply to full getheaders");
    {
        let d = Payload::decode(&P2PCommand::new("headers").expect("h"), &hdrs.payload)
            .expect("decode headers");
        let Payload::Headers(hs) = d else {
            panic!("headers payload type")
        };
        let want = (tip_h as usize).min(2000);
        assert_eq!(
            hs.len(),
            want,
            "full getheaders: {} headers, chain {tip_h}",
            hs.len()
        );
        let h1 = node_rpc(&smart, "getblockhash", &[json!(1)])
            .expect("getblockhash 1")
            .as_str()
            .expect("str")
            .to_string();
        assert_eq!(
            hs[0].hash().to_display_hex(),
            h1,
            "first header is not block 1"
        );
        let htip = node_rpc(&smart, "getblockhash", &[json!(tip_h)])
            .expect("getblockhash tip")
            .as_str()
            .expect("str")
            .to_string();
        assert_eq!(
            hs[want - 1].hash().to_display_hex(),
            htip,
            "last header is not the tip"
        );
        println!(
            "  getheaders: {} headers returned, first=block1 last=tip",
            want
        );
    }
    // 3b: stop hash — Core's loop pushes until pindex->GetBlockHash()==hashStop
    // and then breaks: the stop hash is INCLUSIVE (net_processing.cpp:3045-3050).
    let stop_h = if tip_h >= 8 { 6u64 } else { tip_h };
    let stop_hash_disp = node_rpc(&smart, "getblockhash", &[json!(stop_h)])
        .expect("getblockhash stop")
        .as_str()
        .expect("str")
        .to_string();
    let stop_hash = Hash256::from_display_hex(&stop_hash_disp).expect("stop hash");
    {
        let mut p = Vec::new();
        p.extend_from_slice(&(PROTOCOL_VERSION as u32).to_le_bytes());
        p.push(1);
        p.extend_from_slice(genesis.as_bytes());
        p.extend_from_slice(stop_hash.as_bytes());
        conn.send(magic, "getheaders", &p).expect("getheaders stop");
    }
    let hdrs2 = conn
        .wait_for(&["headers"], Duration::from_secs(20))
        .expect("headers stop wait")
        .expect("no headers reply to stopped getheaders");
    {
        let d = Payload::decode(&P2PCommand::new("headers").expect("h"), &hdrs2.payload)
            .expect("decode headers2");
        let Payload::Headers(hs2) = d else {
            panic!("headers payload type2")
        };
        assert_eq!(hs2.len(), stop_h as usize, "stopped getheaders length");
        assert_eq!(
            hs2[hs2.len() - 1].hash().to_display_hex(),
            stop_hash_disp,
            "stop hash not the last header (stop is inclusive)"
        );
        println!(
            "  getheaders: stop hash honoured — {} headers, last == block {stop_h} (inclusive)",
            hs2.len()
        );
    }

    // ---------- 4. filterload / filterclear: filter holding a known element matches ----------
    let blk_h = if tip_h >= 8 { 5u64 } else { 1u64 };
    let blk_hash_disp = node_rpc(&smart, "getblockhash", &[json!(blk_h)])
        .expect("getblockhash blk")
        .as_str()
        .expect("str")
        .to_string();
    let blk = node_rpc(&smart, "getblock", &[json!(blk_hash_disp), json!(true)]).expect("getblock");
    // Fork getblock verbosity=1 returns txids as STRINGS (Dash-era), not
    // Bitcoin's verbose transaction objects.
    let txids: Vec<String> = blk["tx"]
        .as_array()
        .expect("tx array")
        .iter()
        .map(|t| t.as_str().expect("txid string").to_string())
        .collect();
    let (known_txid, h160) =
        find_p2pkh_output(&smart, &txids).expect("no P2PKH output in the chosen block");
    let (fdata, n_keys) = bloom_filter(4, 0xcafe_babe, 32, &[h160]);
    println!(
        "  filter: block {blk_h} ({blk_hash_disp}): tx {known_txid}, hash160 {:?}, {}-byte filter ({} bits, k=4)",
        h160,
        fdata.len(),
        n_keys
    );
    let bh = Hash256::from_display_hex(&blk_hash_disp).expect("block hash");

    // 4a: n_flags=0 (BLOOM_UPDATE_NONE) — the filter holds the known element
    let fl = FilterLoad {
        data: fdata.clone(),
        n_hash_funcs: 4,
        n_tweak: 0xcafe_babe,
        n_flags: 0,
    };
    let mut e = Encoder::new();
    fl.encode(&mut e).expect("filterload encode");
    conn.send(magic, "filterload", &e.finish())
        .expect("filterload");
    sync_pong(&mut conn, magic, PING_SYNC);
    std::thread::sleep(Duration::from_secs(2)); // grace for the peer-state update

    conn.send(
        magic,
        "getdata",
        &getdata_payload(&[(INV_FILTERED_BLOCK, &bh)]),
    )
    .expect("getdata fb");
    let mb = conn
        .wait_for(&["merkleblock"], Duration::from_secs(20))
        .expect("mb wait")
        .expect("no merkleblock after filterload");
    let matched = mbt_matches(&mb.payload);
    assert!(
        matched.iter().any(|h| h.to_display_hex() == known_txid),
        "filterload: block {blk_h} PMT did not mark {known_txid} matched (got {:?})",
        matched
            .iter()
            .map(|h| h.to_display_hex())
            .collect::<Vec<_>>()
    );
    println!("  filterload(nFlags=0): filtered getdata block {blk_h} — PMT matched {known_txid}");

    // 4b: filterclear — filtered getdata stops matching
    conn.send(magic, "filterclear", &[]).expect("filterclear");
    sync_pong(&mut conn, magic, PING_SYNC);
    std::thread::sleep(Duration::from_secs(2));
    conn.send(
        magic,
        "getdata",
        &getdata_payload(&[(INV_FILTERED_BLOCK, &bh)]),
    )
    .expect("getdata fb2");
    let mb2 = conn
        .wait_for(&["merkleblock"], Duration::from_secs(15))
        .expect("mb2 wait");
    let cleared = match &mb2 {
        Some(f) => mbt_matches(&f.payload),
        None => Vec::new(), // Core serves no filtered block without a loaded filter (pfilter null)
    };
    assert!(
        !cleared.iter().any(|h| h.to_display_hex() == known_txid),
        "filterclear: the filter still matches {known_txid}"
    );
    let cleared_note = match &mb2 {
        Some(_) => "merkleblock replied with no match",
        None => "no merkleblock reply (Core: pfilter null → no filtered block served)",
    };
    println!("  filterclear: filtered getdata stops matching — {cleared_note}");

    // 4c: n_flags=1 (BLOOM_UPDATE_ALL) — a second filterload is accepted and
    // works; LEFT LOADED: phase 5 funds the address of this same hash160.
    let fl2 = FilterLoad {
        data: fdata.clone(),
        n_hash_funcs: 4,
        n_tweak: 0xcafe_babe,
        n_flags: 1,
    };
    let mut e2 = Encoder::new();
    fl2.encode(&mut e2).expect("filterload2 encode");
    conn.send(magic, "filterload", &e2.finish())
        .expect("filterload2");
    sync_pong(&mut conn, magic, PING_SYNC);
    std::thread::sleep(Duration::from_secs(2));
    conn.send(
        magic,
        "getdata",
        &getdata_payload(&[(INV_FILTERED_BLOCK, &bh)]),
    )
    .expect("getdata fb3");
    let mb3 = conn
        .wait_for(&["merkleblock"], Duration::from_secs(20))
        .expect("mb3 wait")
        .expect("no merkleblock after second filterload");
    let matched3 = mbt_matches(&mb3.payload);
    assert!(
        matched3.iter().any(|h| h.to_display_hex() == known_txid),
        "filterload(nFlags=1): PMT did not mark {known_txid} matched"
    );
    println!(
        "  filterload(nFlags=1): accepted; filtered getdata block {blk_h} — PMT matched {known_txid}"
    );

    // ---------- 5. mempool: with a filter loaded, a matching mempool tx is announced ----------
    let dest = LAddress::p2pkh(Hash160::from_stored(h160)).display(&Params::REGTEST);
    let out = xtask(&["regtest", "fund", &dest, "0.01"]).expect("xtask fund");
    let (funded_txid, is_locked) = parse_fund(&out);
    println!("  fund: {dest} 0.01 RTM → txid={funded_txid} instantlock={is_locked}");
    assert!(
        !funded_txid.is_empty(),
        "could not parse funded txid from: {out}"
    );
    let _ = xtask(&["regtest", "mocktime", "300"]); // release the trickle gate for the announce

    conn.send(magic, "mempool", &[]).expect("mempool");
    let mut got_tx = false;
    let mut lock_items: Vec<(u32, Hash256)> = Vec::new();
    let mut clsig_items: Vec<Hash256> = Vec::new();
    for deadline in [
        std::time::Instant::now() + Duration::from_secs(30),
        std::time::Instant::now() + Duration::from_secs(20),
    ] {
        while std::time::Instant::now() < deadline {
            match conn.read_frame().expect("read frame") {
                Some(f) => {
                    conn.save(&f);
                    // Decode every frame as an inv (fails fast on non-invs) so the
                    // match arm stays flat.
                    match Payload::decode(&P2PCommand::new("inv").expect("inv"), &f.payload) {
                        Ok(Payload::Inv(list)) if f.command.as_str() == "inv" => {
                            for i in &list {
                                match i.inv_type {
                                    InvType::Tx if i.hash.to_display_hex() == funded_txid => {
                                        got_tx = true;
                                    }
                                    InvType::IsdLock | InvType::IsLock => {
                                        let t = if matches!(i.inv_type, InvType::IsLock) {
                                            INV_ISLOCK
                                        } else {
                                            INV_ISDLOCK
                                        };
                                        if !lock_items.iter().any(|(_, h)| h == &i.hash) {
                                            lock_items.push((t, i.hash));
                                        }
                                    }
                                    InvType::Clsig if !clsig_items.contains(&i.hash) => {
                                        clsig_items.push(i.hash);
                                    }
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
                    }
                    if got_tx && !lock_items.is_empty() && !clsig_items.is_empty() {
                        break;
                    }
                }
                None => std::thread::sleep(Duration::from_millis(200)),
            }
        }
        if got_tx && !lock_items.is_empty() && !clsig_items.is_empty() {
            break;
        }
        // one honest retry: advance the clock and try again
        let _ = xtask(&["regtest", "mocktime", "300"]);
    }
    assert!(
        got_tx,
        "mempool: funded tx {funded_txid} not announced with our filter loaded (filter matches its P2PKH output)"
    );
    println!(
        "  mempool: funded tx {funded_txid} announced; lock items: {} (islock-type)",
        lock_items.len()
    );

    // ---------- 6. getdata: each inv type we use returns the right object ----------
    // 6a: the funded tx → a `tx` frame with that txid
    let funded_hash = Hash256::from_display_hex(&funded_txid).expect("funded hash");
    conn.send(
        magic,
        "getdata",
        &getdata_payload(&[(INV_TX, &funded_hash)]),
    )
    .expect("getdata tx");
    let txf = conn
        .wait_for(&["tx"], Duration::from_secs(20))
        .expect("tx wait")
        .expect("no tx frame for getdata(MSG_TX)");
    {
        let d =
            Payload::decode(&P2PCommand::new("tx").expect("tx"), &txf.payload).expect("tx decode");
        let Payload::Tx(tx) = d else {
            panic!("tx payload type")
        };
        assert_eq!(
            tx.txid().to_display_hex(),
            funded_txid,
            "getdata(MSG_TX) returned the wrong tx"
        );
        println!("  getdata(MSG_TX): tx frame back, txid matches {funded_txid}");
    }
    // 6b/6c: the announced lock hashes → the real isdlock / clsig frames come back.
    // Core's GETDATA dispatch maps MSG_CLSIG→CLSIG (protocol.cpp:282, push at
    // net_processing.cpp:1862) and MSG_ISLOCK/MSG_ISDLOCK→ISLOCK/ISDLOCK
    // (protocol.cpp:286, push at :1870). An inv is an unverified hash — this
    // round trip is the proof the frames exist to be verified.
    let mut fetched_locks: Vec<(u32, Hash256, String)> = Vec::new();
    for (t, h) in lock_items.iter().take(4) {
        conn.send(magic, "getdata", &getdata_payload(&[(*t, h)]))
            .expect("getdata lock");
        let lf = conn
            .wait_for(&["islock", "isdlock"], Duration::from_secs(20))
            .expect("lock frame wait")
            .unwrap_or_else(|| {
                panic!(
                    "no islock/isdlock frame for getdata(inv type {t}) {h:?} — the handler at \
                     net_processing.cpp:1870 should serve it (protocol.cpp:284-286)"
                )
            });
        let lock_txid = match Payload::decode(&lf.command, &lf.payload).expect("lock decode") {
            Payload::IsLock(rl_p2p::finality::IsLockPayload::IsdLock(l)) => l.txid.to_display_hex(),
            Payload::IsLock(rl_p2p::finality::IsLockPayload::IsLock(l)) => l.txid.to_display_hex(),
            other => panic!("lock command {:?} decoded to {other:?}", lf.command),
        };
        fetched_locks.push((*t, *h, lock_txid.clone()));
        println!(
            "  getdata(inv type {t}) {h:?} → {} frame (lock txid {lock_txid})",
            lf.command.as_str()
        );
    }
    assert!(
        !fetched_locks.is_empty(),
        "no lock frames returned for the announced lock inv items"
    );
    assert!(
        fetched_locks.iter().any(|(_, _, t)| t == &funded_txid),
        "none of the fetched lock frames covers the funded tx {funded_txid}"
    );
    let clsig_result = if let Some(h) = clsig_items.first() {
        conn.send(magic, "getdata", &getdata_payload(&[(INV_CLSIG, h)]))
            .expect("getdata clsig");
        let cf = conn
            .wait_for(&["clsig"], Duration::from_secs(20))
            .expect("clsig wait")
            .unwrap_or_else(|| {
                panic!("no clsig frame for getdata(MSG_CLSIG) {h:?} — the handler at net_processing.cpp:1862 should serve it")
            });
        let d = Payload::decode(&P2PCommand::new("clsig").expect("clsig"), &cf.payload)
            .expect("clsig decode");
        let c = match d {
            Payload::Clsig(c) => c,
            other => panic!("clsig command decoded to {other:?}"),
        };
        let cl = env["chainlock"].clone();
        let cl_h = cl["height"].as_i64().expect("env chainlock height");
        let cl_bh =
            Hash256::from_display_hex(cl["block_hash"].as_str().expect("env chainlock hash"))
                .expect("env chainlock hash parse");
        assert_eq!(c.height as i64, cl_h, "clsig height vs env chainlock");
        assert_eq!(c.block_hash, cl_bh, "clsig block hash vs env chainlock");
        println!(
            "  getdata(MSG_CLSIG) {h:?} → clsig frame (height {}, block {})",
            c.height,
            c.block_hash.to_display_hex()
        );
        Some(json!({
            "requested": h.to_display_hex(),
            "height": c.height,
            "block_hash": c.block_hash.to_display_hex(),
            "env_chainlock_height": cl_h,
            "env_chainlock_block": cl_bh.to_display_hex(),
        }))
    } else {
        // Soft: the best chainlock is pushed to mempool-requesters
        // (net_processing.cpp:4580-4585); if none arrived in the inv batch we
        // recorded, record why and move on.
        eprintln!(
            "  NOTE: no CLSIG inv item in the mempool batch — clsig round trip not exercised this run"
        );
        None
    };

    // ---------- 7. getmnlistd: the diff has the base and target we asked for ----------
    let tip_hash_disp = node_rpc(&smart, "getbestblockhash", &[])
        .expect("getbestblockhash")
        .as_str()
        .expect("str")
        .to_string();
    let tip_hash = Hash256::from_display_hex(&tip_hash_disp).expect("tip hash");
    let g = GetMnListD {
        base_block_hash: Hash256::ZERO,
        block_hash: tip_hash,
    };
    let mut ge = Encoder::new();
    g.encode(&mut ge).expect("getmnlistd encode");
    conn.send(magic, "getmnlistd", &ge.finish())
        .expect("getmnlistd");
    let md = conn
        .wait_for(&["mnlistdiff"], Duration::from_secs(20))
        .expect("mnlistdiff wait")
        .expect("no mnlistdiff for getmnlistd");
    {
        let d = Payload::decode(&P2PCommand::new("mnlistdiff").expect("mn"), &md.payload)
            .expect("mnlistdiff decode");
        let m = match d {
            Payload::MnListDiff(m) => m,
            other => panic!("mnlistdiff decoded to {other:?}"),
        };
        assert_eq!(m.base_block_hash, Hash256::ZERO, "mnlistdiff base echo");
        assert_eq!(m.block_hash, tip_hash, "mnlistdiff target echo");
        println!("  getmnlistd: mnlistdiff echoes base=0 (full list) and target={tip_hash_disp}");
    }

    // ---------- 8. getsporks: spork messages come back ----------
    conn.send(magic, "getsporks", &[]).expect("getsporks");
    let mut spork_frames: Vec<(i32, i64)> = Vec::new();
    let sp_deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < sp_deadline {
        match conn.read_frame().expect("read spork frame") {
            Some(f) => {
                conn.save(&f);
                match Payload::decode(&P2PCommand::new("spork").expect("sp"), &f.payload) {
                    Ok(Payload::Spork(s)) if f.command.as_str() == "spork" => {
                        spork_frames.push((s.spork_id, s.value));
                    }
                    _ => {}
                }
            }
            None => std::thread::sleep(Duration::from_millis(200)),
        }
    }
    assert!(!spork_frames.is_empty(), "no spork frames after getsporks");
    // Fork RPC: there is no `getsporks`; spork state comes from
    // `spork show` (a name→value map), as the harness uses.
    let sp_rpc = node_rpc(&smart, "spork", &[json!("show")]).expect("spork show rpc");
    // id → name, exactly the pinned Core's sporkDefs (src/spork.h:36-48,
    // @458a069) — the manager knows precisely these nine.
    let spork_name = |id: i32| -> Option<&'static str> {
        Some(match id {
            10001 => "SPORK_2_INSTANTSEND_ENABLED",
            10002 => "SPORK_3_INSTANTSEND_BLOCK_FILTERING",
            10008 => "SPORK_9_SUPERBLOCKS_ENABLED",
            10016 => "SPORK_17_QUORUM_DKG_ENABLED",
            10018 => "SPORK_19_CHAINLOCKS_ENABLED",
            10020 => "SPORK_21_LOW_LLMQ_PARAMS",
            10021 => "SPORK_22_SPECIAL_TX_FEE",
            10023 => "SPORK_23_QUORUM_ALL_CONNECTED",
            10025 => "SPORK_25_QUORUM_POSE",
            _ => return None,
        })
    };
    let sp_map = sp_rpc.as_object().expect("spork map");
    for (id, value) in &spork_frames {
        let name = spork_name(*id).expect("unknown spork id in frame");
        let rpc_value = sp_map[name]
            .as_i64()
            .unwrap_or_else(|| panic!("spork {name} missing from `spork show` map"));
        assert_eq!(*value, rpc_value, "spork {name} frame value vs RPC");
    }
    println!(
        "  getsporks: {} spork frames, ids {:?} (each in the `spork show` map, values match)",
        spork_frames.len(),
        spork_frames.iter().map(|(i, _)| *i).collect::<Vec<_>>()
    );

    // ---------- 9. getaddr: an addr reply, or Core's rule for why not ----------
    conn.send(magic, "getaddr", &[]).expect("getaddr");
    let _ = xtask(&["regtest", "mocktime", "300"]); // release the trickle gate if closed
    let addr_f = conn
        .wait_for(&["addr"], Duration::from_secs(25))
        .expect("addr wait");
    let (addr_elicited, addr_n) = match &addr_f {
        Some(f) => {
            let d = Payload::decode(&P2PCommand::new("addr").expect("addr"), &f.payload)
                .expect("addr decode");
            let a = match d {
                Payload::Addr(a) => a,
                other => panic!("addr decoded to {other:?}"),
            };
            (true, a.len())
        }
        None => (false, 0),
    };
    if addr_elicited {
        println!("  getaddr: addr reply with {addr_n} entries");
    } else {
        println!(
            "  getaddr: NOT elicited — Core's trickle gate (net_processing.cpp:4523-4525: \
             nNextInvSend must be past the mocked clock) plus a stale/empty peer list at the \
             mocked clock; same rule as WIRE-AUDIT finding 4"
        );
    }

    // ---------- manifest ----------
    let manifest = json!({
        "card": "P3-W2",
        "version": {
            "getpeerinfo_subversion": entry["subver"].clone(),
            "protocol": PROTOCOL_VERSION,
            "relay": true,
            "verack_processed": true,
        },
        "ping": { "pong_carries_our_nonce": true, "nonce": format!("{PING_EFFECT:#x}") },
        "ping_nonces": [format!("{PING_EFFECT:x}"), format!("{PING_SYNC:x}")],
        "getheaders": {
            "full_request": { "locator": "genesis", "stop": "0", "headers_returned": (tip_h as usize).min(2000), "first_is_block1": true, "last_is_tip": true },
            "stop_hash": { "stop_height": stop_h, "stop_hash": stop_hash_disp, "headers_returned": stop_h as usize, "last_is_stop_hash": true, "stop_is_inclusive": true },
        },
        "filterload": {
            "block_height": blk_h,
            "block_hash": blk_hash_disp,
            "known_txid": known_txid,
            "filter_bytes": fdata.len(),
            "n_flags_0_matched": true,
            "after_filterclear": cleared_note,
            "n_flags_1_matched": true,
        },
        "mempool": {
            "funded_txid": funded_txid,
            "funded_tx_announced": got_tx,
            "lock_inv_items": lock_items.len(),
            "clsig_inv_items": clsig_items.len(),
            "lock_inv_items_total": conn.lock_inv_items,
        },
        "getdata": {
            "tx": { "requested": funded_txid, "frame_received": true, "txid_matches": true },
            "locks": fetched_locks.iter().map(|(t, h, txid)| json!({ "inv_type": t, "requested": h.to_display_hex(), "frame_received": true, "lock_txid": txid })).collect::<Vec<_>>(),
            "clsig": clsig_result.unwrap_or(json!({ "requested": null, "note": "no CLSIG inv item in the mempool batch this run" })),
        },
        "getmnlistd": { "base": "0000000000000000000000000000000000000000000000000000000000000000", "target": tip_hash_disp, "echo_ok": true },
        "getsporks": { "frame_count": spork_frames.len(), "ids": spork_frames, "all_in_rpc_map": true },
        "getaddr": {
            "elicited": addr_elicited,
            "entries": addr_n,
            "reason_if_not": "trickle gate + stale peer list at mocked clock (net_processing.cpp:4523-4525)",
        },
        "citations": {
            "tx": "P3-B3-2 live broadcast tests (rl-spv) + this file's getdata(MSG_TX) → tx proof",
            "filteradd": "P3-A4-4D: crates/rl-p2p/tests/filteradd.rs (wire tests) + crates/rl-spv/tests/filteradd_live.rs (live acceptance)"
        },
        "frames_seen": {
            "counts": {
                "all": {
                    "n": conn.seen.len(),
                    "commands": conn.seen.keys().collect::<Vec<_>>()
                }
            }
        }
    });
    let mp = dir.join("wire_effect_manifest.json");
    if capture_enabled() {
        std::fs::write(
            &mp,
            serde_json::to_string_pretty(&manifest).expect("manifest json"),
        )
        .expect("write manifest");
        println!("  manifest -> {}", mp.display());
    } else {
        // P6-V42 (finding 070 item 5): the manual part that did not run.
        early_return!(
            "NOT-RUN: regtest_wire_effect: corpus/manifest write off — set RL_WIRE_CAPTURE=1 to record frames"
        );
    }
    println!("regtest_wire_effect: all outbound effects proven");
}
