//! P4-B1-R5 finding (review, scratch-only): `TcpHiddenFetcher::fetch_many`
//! must keep the per-hash `fetch` contract — endpoints tried in order,
//! a hash no endpoint serves fails with the LAST endpoint's error. With
//! the first endpoint dead, the healthy second must still serve the
//! whole batch. This test FAILS against the current code (the `retain`
//! drops errored hashes after the first endpoint).
//!
//! P4-B1-F11 adaptation: the reviewer's repro imported `rl_p2p` directly,
//! but the PLAN §4.3 layering (xtask deps-check) forbids ANY dependency
//! of `rl-core` on `rl-p2p`, dev-dependency included. So the scripted
//! peer below speaks the same wire protocol with `rl-primitives` only —
//! frame layout `magic|cmd12|len4|sha256d4|payload`, the version handshake
//! per Core's `CNetMsgVersion` receive semantics — and the test logic and
//! assertions are unchanged from the repro.
#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rl_core::live::TcpHiddenFetcher;
use rl_core::spv::HiddenBlockFetcher;
use rl_primitives::block::{Block, BlockHash, BlockHeader};
use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::hash::sha256d;
use rl_primitives::tx::{RawTx, TxOut};
use rl_spv::peers::Endpoint;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MAGIC: [u8; 4] = [0x70, 0x8d, 0x8e, 0x8f];

fn block(i: u64) -> Block {
    let coinbase = RawTx {
        version: 3,
        tx_type: 0,
        inputs: Vec::new(),
        outputs: vec![TxOut {
            script: vec![0x51],
            value: 1_000_000 + i,
        }],
        nlocktime: 0,
        extra_payload: Vec::new(),
    };
    let header = BlockHeader {
        version: 0x04,
        prev_block: if i == 0 {
            BlockHash::ZERO
        } else {
            block(i - 1).header.hash()
        },
        merkle_root: BlockHash::ZERO,
        time: 1_700_000_000 + i as u32 * 10,
        bits: 0,
        nonce: i as u32,
    };
    Block {
        header,
        transactions: vec![coinbase],
    }
}

fn encode(b: &Block) -> Vec<u8> {
    let mut e = Encoder::new();
    b.encode(&mut e).unwrap();
    e.finish()
}

fn blocks(n: usize) -> Vec<(BlockHash, Vec<u8>)> {
    (0..n as u64)
        .map(|i| {
            let b = block(i);
            (b.header.hash(), encode(&b))
        })
        .collect()
}

fn map_of(pairs: &[(BlockHash, Vec<u8>)]) -> HashMap<BlockHash, Vec<u8>> {
    pairs.iter().map(|(h, p)| (*h, p.clone())).collect()
}

fn hashes_of(pairs: &[(BlockHash, Vec<u8>)]) -> Vec<BlockHash> {
    pairs.iter().map(|(h, _)| *h).collect()
}

// --- minimal P2P wire helpers (mirror rl-p2p's framing/handshake; rl-core
// may not depend on rl-p2p, so the scripted peer speaks the protocol with
// rl-primitives only) -----------------------------------------------------

/// One frame: `magic | command (NUL-padded to 12) | length (u32 LE) |
/// checksum (first 4 of SHA-256d(payload)) | payload`.
fn frame(magic: [u8; 4], cmd: &str, payload: &[u8]) -> Vec<u8> {
    let checksum = sha256d(payload);
    let mut raw = [0u8; 12];
    raw[..cmd.len()].copy_from_slice(cmd.as_bytes());
    let mut out = Vec::with_capacity(24 + payload.len());
    out.extend_from_slice(&magic);
    out.extend_from_slice(&raw);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&checksum[..4]);
    out.extend_from_slice(payload);
    out
}

/// Read one complete frame; verify magic and checksum.
async fn read_frame(t: &mut tokio::net::TcpStream) -> Result<(String, [u8; 4], Vec<u8>), String> {
    let mut header = [0u8; 24];
    t.read_exact(&mut header).await.map_err(|e| e.to_string())?;
    let magic = [header[0], header[1], header[2], header[3]];
    let cmd: String = header[4..16]
        .iter()
        .take_while(|&&b| b != 0)
        .map(|b| *b as char)
        .collect();
    let len = u32::from_le_bytes([header[16], header[17], header[18], header[19]]);
    if len > 4 * 1024 * 1024 {
        return Err(format!(
            "payload of {len} bytes exceeds the protocol maximum"
        ));
    }
    let mut payload = vec![0u8; len as usize];
    t.read_exact(&mut payload)
        .await
        .map_err(|e| e.to_string())?;
    let cs = sha256d(&payload);
    if cs[..4] != [header[20], header[21], header[22], header[23]] {
        return Err("frame checksum mismatch".to_string());
    }
    Ok((cmd, magic, payload))
}

/// The peer's `version` frame. The optional tail segments decode "only
/// while bytes remain", so the mandatory head — protocol version
/// (70220 ≥ the client's 70219 minimum), services, time, 26-byte addrMe
/// (services+ip+port) — is enough for the client to accept the peer.
fn peer_version() -> Vec<u8> {
    let mut p = Vec::with_capacity(46);
    p.extend_from_slice(&70220i32.to_le_bytes());
    p.extend_from_slice(&0u64.to_le_bytes());
    p.extend_from_slice(&1_700_000_000i64.to_le_bytes());
    p.extend_from_slice(&[0u8; 26]);
    frame(MAGIC, "version", &p)
}

/// Parse a `getdata` payload: compact-size count, then per entry a u32
/// inv-type (2 = block) and the 32 stored hash bytes.
fn parse_getdata(payload: &[u8]) -> Vec<BlockHash> {
    let (n, off) = match payload[0] {
        0..=0xFC => (payload[0] as usize, 1),
        0xFD => ((payload[1] as u16 | (payload[2] as u16) << 8) as usize, 3),
        c => panic!("unexpected compact size {c} in getdata"),
    };
    let mut out = Vec::with_capacity(n);
    let mut i = off;
    for _ in 0..n {
        let ty = u32::from_le_bytes([payload[i], payload[i + 1], payload[i + 2], payload[i + 3]]);
        assert_eq!(ty, 2, "inv type must be block");
        i += 4;
        let mut h = [0u8; 32];
        h.copy_from_slice(&payload[i..i + 32]);
        i += 32;
        out.push(BlockHash::from_stored(h));
    }
    out
}

/// One connection: read our `version`, reply with the peer's `version`,
/// read our `verack`, then the ONE `getdata` and serve every requested
/// block in request order.
async fn serve_in_order(t: &mut tokio::net::TcpStream, blocks: &HashMap<BlockHash, Vec<u8>>) {
    let invs = loop {
        let (cmd, magic, payload) = read_frame(t).await.unwrap();
        assert_eq!(magic, MAGIC, "peer speaks the test magic");
        match cmd.as_str() {
            "version" => {
                t.write_all(&peer_version()).await.unwrap();
                let (verack, _, _) = read_frame(t).await.unwrap();
                assert_eq!(verack, "verack");
            }
            "getdata" => break parse_getdata(&payload),
            other => panic!("unexpected frame before the getdata: {other}"),
        }
    };
    for h in invs {
        let payload = blocks.get(&h).cloned().unwrap();
        t.write_all(&frame(MAGIC, "block", &payload)).await.unwrap();
    }
}

async fn scripted_peer<F, Fut>(conns: &Arc<AtomicUsize>, handle: F) -> std::net::SocketAddr
where
    F: Fn(tokio::net::TcpStream) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let c = Arc::clone(conns);
    tokio::spawn(async move {
        loop {
            let (stream, _) = match listener.accept().await {
                Ok(s) => s,
                Err(_) => break,
            };
            c.fetch_add(1, Ordering::SeqCst);
            let t = stream;
            handle(t).await;
        }
    });
    addr
}

/// A dead FIRST endpoint must not poison the batch: the per-hash `fetch`
/// contract (live.rs doc) tries the wired endpoints in order and reports
/// the LAST endpoint's error, so with endpoint 1 refusing connections the
/// healthy endpoint 2 serves all 16 over one connection.
#[tokio::test]
async fn a_dead_first_endpoint_does_not_poison_the_batch() {
    let pairs = blocks(16);
    let blocks = Arc::new(map_of(&pairs));
    // Endpoint 1: a port nothing listens on → connection refused.
    let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_port = dead.local_addr().unwrap().port();
    drop(dead);
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Endpoint 2: the scripted peer that serves every requested block.
    let conns = Arc::new(AtomicUsize::new(0));
    let addr = scripted_peer(&conns, move |t| {
        let b = Arc::clone(&blocks);
        async move {
            let mut t = t;
            serve_in_order(&mut t, &b).await;
        }
    })
    .await;

    let fetcher = TcpHiddenFetcher::new(
        MAGIC,
        vec![
            Endpoint::new("127.0.0.1", dead_port),
            Endpoint::new("127.0.0.1", addr.port()),
        ],
        None,
    );
    let res = fetcher.fetch_many(&hashes_of(&pairs), None).await;
    assert_eq!(res.len(), 16, "one result per requested hash");
    let errs: Vec<String> = res
        .iter()
        .filter_map(|r| r.as_ref().err().map(|e| e.to_string()))
        .collect();
    assert!(
        errs.is_empty(),
        "the healthy fallback endpoint serves the whole batch, but every hash failed: {errs:?}"
    );
    for (i, (r, (want, _))) in res.iter().zip(pairs.iter()).enumerate() {
        let got = r
            .as_ref()
            .unwrap_or_else(|e| panic!("hash {i} failed: {e}"));
        assert_eq!(
            &got.header.hash(),
            want,
            "result {i} is the requested block"
        );
    }
    assert_eq!(
        conns.load(Ordering::SeqCst),
        1,
        "exactly one connection — to the live endpoint"
    );
}

/// P4-B1-F11 decision 3: when NO endpoint serves a hash, each result
/// carries the LAST endpoint's error — the per-hash `fetch` contract
/// (errors overwrite as later endpoints fail, so the last one wins).
#[tokio::test]
async fn every_dead_endpoint_reports_the_last_endpoint_error_per_hash() {
    let pairs = blocks(16);
    // Two dead ports: bind, read the port, drop → connection refused.
    let d1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead1 = d1.local_addr().unwrap();
    drop(d1);
    let d2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead2 = d2.local_addr().unwrap();
    drop(d2);
    tokio::time::sleep(Duration::from_millis(50)).await;

    let fetcher = TcpHiddenFetcher::new(
        MAGIC,
        vec![
            Endpoint::new("127.0.0.1", dead1.port()),
            Endpoint::new("127.0.0.1", dead2.port()),
        ],
        None,
    );
    let res = fetcher.fetch_many(&hashes_of(&pairs), None).await;
    assert_eq!(res.len(), 16, "one result per requested hash");
    for (i, r) in res.iter().enumerate() {
        let err = r
            .as_ref()
            .err()
            .unwrap_or_else(|| panic!("hash {i} unexpectedly succeeded"));
        assert_eq!(
            err.endpoint,
            format!("127.0.0.1:{}", dead2.port()),
            "hash {i} carries the LAST endpoint's error"
        );
    }
}

/// P6-X116: the single-block fetch asks a resting peer (its connect failed in
/// a batch) last, so a block the other peer has costs no dead connect.
#[tokio::test]
async fn the_single_fetch_asks_a_resting_peer_last() {
    let pairs = blocks(16);
    let blocks = Arc::new(map_of(&pairs));
    let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_port = dead.local_addr().unwrap().port();
    drop(dead);
    let conns = Arc::new(AtomicUsize::new(0));
    let addr = scripted_peer(&conns, move |t| {
        let b = Arc::clone(&blocks);
        async move {
            let mut t = t;
            serve_in_order(&mut t, &b).await;
        }
    })
    .await;
    let fetcher = TcpHiddenFetcher::new(
        MAGIC,
        vec![
            Endpoint::new("127.0.0.1", dead_port),
            Endpoint::new("127.0.0.1", addr.port()),
        ],
        None,
    );
    let res = fetcher.fetch_many(&hashes_of(&pairs), None).await;
    assert!(res.iter().all(Result::is_ok), "the live peer serves all");

    // The dead port counts its connects from here on.
    let back = tokio::net::TcpListener::bind(("127.0.0.1", dead_port))
        .await
        .unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let a = Arc::clone(&asked);
    tokio::spawn(async move {
        while back.accept().await.is_ok() {
            a.fetch_add(1, Ordering::SeqCst);
        }
    });
    let got = fetcher.fetch(pairs[3].0).await.unwrap();
    assert_eq!(got.header.hash(), pairs[3].0);
    assert_eq!(
        asked.load(Ordering::SeqCst),
        0,
        "the resting peer is not asked"
    );
}
