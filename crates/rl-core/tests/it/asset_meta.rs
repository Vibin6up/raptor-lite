//! P4-A3 acceptance: the asset metadata resolver's ladder (PLAN §6.8) —
//! local cache → proven NewAsset via A1-2's verifier → configured
//! explorer → raw id — against rl-electrum's scripted-server pattern
//! plus a loopback HTTP explorer. No live network.
//!
//! Card decisions pinned here:
//! - a proven NewAsset tx gives `verified` decimals (rung 2);
//! - a tampered proof falls through to `unverified` (explorer configured)
//!   or `raw` (none configured) — nothing unproven is ever reported as
//!   proven;
//! - the cache (migration 4) survives a restart, and a cached
//!   `Verified` row short-circuits the ladder without a request;
//! - writes are rank-monotone (`verified` > `unverified` > `raw`);
//! - `Core::asset_meta_source` reads the cache for P4-B3-2's refusal;
//! - P4F-5: the sync-side step (`SpvRuntime::resolve_held_assets`) takes an
//!   empty table to a `Verified` row for every held asset (the wiring the
//!   send gate needs), derives the height from the first output's
//!   `get_history` when none is supplied, stores sub-assets as `ROOT|sub`
//!   (finding 008), and stays silent toward Electrum when it is off.
//! - P5-FX-024 (Fable 024): a cached `raw`/`unverified` row no longer
//!   answers at rung 1 — the next retry goes to the network rungs and
//!   can upgrade the row; the sync-side failure warning is one plain
//!   sentence per asset per session, never a `Debug` dump.
//! - P6-X41: a creating address too busy for the history cap (P6-V40a)
//!   no longer ends rung 2 — the height comes from the server's verbose
//!   `transaction.get` instead, still bound by the merkle proof.
#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use rl_core::api::{Core, CoreConfig, CoreError, CoreWarning, CreateWallet, Event, SecretString};
use rl_core::asset_meta::{CachedMeta, Explorer, cache_get, cache_upsert, resolve};
use rl_core::spv::{
    ClPhase, ElectrumConfig, HeaderPhase, MempoolPhase, ScanPhase, SpvError, SpvEvent, SpvRuntime,
    SpvSide,
};
use rl_core::{Chain, MetaSource, Params};
use rl_electrum::{
    CheckpointAnchor, ElectrumClient, Endpoint, HeldHeaders, MAX_HISTORY_PER_ADDRESS, raw_tx_id,
    verify_raw_tx_id,
};
use rl_primitives::address::Address;
use rl_primitives::block::{BlockHash, BlockHeader};
use rl_primitives::encoding::Decodable;
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::merkle::merkle_root;
use rl_primitives::tx::AssetMeta;
use rl_services::ServiceClient;
use rl_spv::bloom::policy::WatchSet;
use rl_spv::store::Store as ChainStore;
use rl_store::WalletDb;
use rl_wallet::ledger::{Ledger, LedgerEvent};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use crate::core_guard::CoreOnly;

// ---------------------------------------------------------------------------
// scripted Electrum server (same pattern as rl-electrum/tests/proof.rs)
// ---------------------------------------------------------------------------

/// Spawn a one-shot TCP server that accepts one connection and writes
/// every recorded reply back-to-back (newline-terminated); request
/// lines the client sends are forwarded to `rx_requests`.
async fn spawn_scripted(replies: Vec<String>) -> (SocketAddr, mpsc::UnboundedReceiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let (req_tx, rx_requests) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let (stream, _) = match listener.accept().await {
            Ok(conn) => conn,
            Err(_) => return,
        };
        let (read_half, mut write_half) = tokio::io::split(stream);
        for reply in replies {
            let mut line = reply;
            line.push('\n');
            if write_half.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
        let _ = write_half.flush().await;
        let mut reader = tokio::io::BufReader::new(read_half);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
            if line.trim().is_empty() {
                break;
            }
            let _ = req_tx.send(line.trim().to_string());
        }
    });
    (addr, rx_requests)
}

async fn client_with(replies: Vec<String>) -> (ElectrumClient, mpsc::UnboundedReceiver<String>) {
    let (addr, rx_requests) = spawn_scripted(replies).await;
    let client = ElectrumClient::connect(&Endpoint::tcp("127.0.0.1", addr.port()))
        .await
        .expect("connect")
        .with_read_timeout(Duration::from_secs(5));
    (client, rx_requests)
}

async fn take_request(rx: &mut mpsc::UnboundedReceiver<String>) -> Value {
    let line = rx.recv().await.expect("request line");
    serde_json::from_str(&line).expect("request is valid JSON")
}

/// Like [`spawn_scripted`] but accepts many connections in parallel,
/// each served the same reply script (the Fable-024 retry test talks
/// to it once per retry; request forwarding is not needed there).
async fn spawn_scripted_many(replies: Vec<String>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let replies = replies.clone();
            tokio::spawn(async move {
                let (read_half, mut write_half) = tokio::io::split(stream);
                for reply in &replies {
                    let mut line = reply.clone();
                    line.push('\n');
                    if write_half.write_all(line.as_bytes()).await.is_err() {
                        break;
                    }
                }
                let _ = write_half.flush().await;
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            });
        }
    });
    addr
}

// ---------------------------------------------------------------------------
// scripted explorer (loopback HTTP, one canned body)
// ---------------------------------------------------------------------------

async fn spawn_explorer(body: String) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let (stream, _) = match listener.accept().await {
            Ok(conn) => conn,
            Err(_) => return,
        };
        let (mut read_half, mut write_half) = tokio::io::split(stream);
        let mut buf = Vec::new();
        loop {
            match read_half.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let saw_end = std::str::from_utf8(&buf)
                .map(|s| s.contains("\r\n\r\n"))
                .unwrap_or(false);
            if saw_end || buf.len() > 8192 {
                break;
            }
        }
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = write_half.write_all(resp.as_bytes()).await;
        let _ = write_half.flush().await;
    });
    addr
}

/// The documented explorer.raptoreum.com `/api/asset` reply shape.
fn explorer_body(name: &str, decimals: u8, unique: bool, reference_hash: &str) -> String {
    let ref_hash = if reference_hash.is_empty() {
        Value::Null
    } else {
        json!(reference_hash)
    };
    json!({
        "success": "true",
        "asset": {
            "Asset_name": name,
            "Isunique": unique,
            "Decimalpoint": decimals,
            "ReferenceHash": ref_hash,
        },
    })
    .to_string()
}

// ---------------------------------------------------------------------------
// fixtures
// ---------------------------------------------------------------------------

/// Deterministic fake hash `n` (the bytes of `n`, double-hashed).
fn h(n: u8) -> Hash256 {
    Hash256::of(&[n; 32])
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A header whose merkle root is `root` (the other fields are fake).
fn header_with(root: Hash256) -> BlockHeader {
    BlockHeader {
        version: 0x4000_0001,
        prev_block: h(0xFF),
        merkle_root: root,
        time: 1_700_000_000,
        bits: 0x1D_00_00_00,
        nonce: 7,
    }
}

/// The sibling path for `pos` in the full tree over `leaves` (Core's
/// pairing rule, last leaf duplicated at odd levels).
fn branch_for(leaves: &[Hash256], pos: usize) -> Vec<Hash256> {
    let mut level = leaves.to_vec();
    let mut pos = pos;
    let mut out = Vec::new();
    while level.len() > 1 {
        if !level.len().is_multiple_of(2) {
            level.push(level.last().copied().unwrap());
        }
        out.push(if pos.is_multiple_of(2) {
            level[pos + 1]
        } else {
            level[pos - 1]
        });
        pos /= 2;
        level = level
            .chunks_exact(2)
            .map(|p| merkle_root(&[p[0], p[1]]))
            .collect();
    }
    out
}

/// "The headers we hold": a base/tip range plus the stored headers.
#[derive(Clone)]
struct Store {
    base: u64,
    tip: u64,
    map: BTreeMap<u64, BlockHeader>,
}

impl Store {
    fn hold(mut self, height: u64, header: BlockHeader) -> Self {
        self.map.insert(height, header);
        self
    }
}

impl HeldHeaders for Store {
    fn base(&self) -> u64 {
        self.base
    }
    fn tip(&self) -> u64 {
        self.tip
    }
    fn header_at(&self, height: u64) -> Option<BlockHeader> {
        self.map.get(&height).cloned()
    }
}

/// A serialized NewAsset tx (version 3, type 8): no inputs/outputs, and
/// the vExtraPayload carrying the CNewAssetTx head — u16 version, varstr
/// name, u8 updatable, u8 unique, u16 maxMintCount, u8 decimalPoint,
/// varstr referenceHash (Core serialization order).
fn new_asset_raw(name: &str, decimals: u8, unique: bool, reference_hash: &str) -> Vec<u8> {
    let mut ep = Vec::new();
    ep.extend_from_slice(&1u16.to_le_bytes()); // CNewAssetTx version
    assert!(name.len() < 0xfd, "fixture name stays a 1-byte varstr");
    ep.push(name.len() as u8);
    ep.extend_from_slice(name.as_bytes());
    ep.push(1); // updatable
    ep.push(u8::from(unique));
    ep.extend_from_slice(&0u16.to_le_bytes()); // maxMintCount
    ep.push(decimals);
    assert!(
        reference_hash.len() < 0xfd,
        "fixture referenceHash stays a 1-byte varstr"
    );
    ep.push(reference_hash.len() as u8);
    ep.extend_from_slice(reference_hash.as_bytes());

    let mut raw = Vec::new();
    // n32bitVersion packs nVersion (low 16) | nType (high 16) into ONE u32.
    let n32 = 3u32 | (8u32 << 16);
    raw.extend_from_slice(&n32.to_le_bytes());
    raw.push(0); // 0 inputs
    raw.push(0); // 0 outputs
    raw.extend_from_slice(&0u32.to_le_bytes()); // nLockTime
    assert!(ep.len() < 0xfd, "fixture payload stays a 1-byte varint");
    raw.push(ep.len() as u8); // vExtraPayload length
    raw.extend_from_slice(&ep);
    raw
}

/// A plain RTM tx (version 1, type 0) — not a NewAsset.
fn plain_raw() -> Vec<u8> {
    let mut raw = Vec::new();
    let n32 = 1u32; // version 1, type 0
    raw.extend_from_slice(&n32.to_le_bytes());
    raw.push(0); // 0 inputs
    raw.push(0); // 0 outputs
    raw.extend_from_slice(&0u32.to_le_bytes()); // nLockTime
    raw
}

/// A NewAsset raw with the FULL `CNewAssetTx` tail (Core serialization
/// order, after the head and referenceHash): fee u16, type u8,
/// targetAddress (20 B), issueFrequency u8, amount i64 LE, ownerAddress
/// (20 B), collateralAddress (20 B), `isRoot` u8 — and, when `is_root` is
/// false, the root id varstr (finding 008). `output` adds one zero-value
/// output whose script gives `derive_height`'s `get_history` a scripthash
/// to query.
#[allow(clippy::too_many_arguments)] // the full CNewAssetTx tail, Core field order
fn new_asset_tail_raw(
    name: &str,
    decimals: u8,
    unique: bool,
    reference_hash: &str,
    amount: i64,
    is_root: bool,
    root_id: Option<&str>,
    output: Option<Vec<u8>>,
) -> Vec<u8> {
    let mut ep = Vec::new();
    ep.extend_from_slice(&1u16.to_le_bytes()); // CNewAssetTx version
    assert!(name.len() < 0xfd, "fixture name stays a 1-byte varstr");
    ep.push(name.len() as u8);
    ep.extend_from_slice(name.as_bytes());
    ep.push(1); // updatable
    ep.push(u8::from(unique));
    ep.extend_from_slice(&0u16.to_le_bytes()); // maxMintCount
    ep.push(decimals);
    assert!(
        reference_hash.len() < 0xfd,
        "fixture referenceHash stays a 1-byte varstr"
    );
    ep.push(reference_hash.len() as u8);
    ep.extend_from_slice(reference_hash.as_bytes());
    // The tail (CNewAssetTx order): fee, type, target, frequency, amount,
    // owner, collateral, isRoot [, rootId].
    ep.extend_from_slice(&0u16.to_le_bytes()); // fee
    ep.push(0); // type
    ep.extend_from_slice(&[0u8; 20]); // targetAddress
    ep.push(0); // issueFrequency
    ep.extend_from_slice(&amount.to_le_bytes()); // amount (base units)
    ep.extend_from_slice(&[0u8; 20]); // ownerAddress
    ep.extend_from_slice(&[0u8; 20]); // collateralAddress
    ep.push(u8::from(is_root)); // isRoot
    if let Some(root_id) = root_id {
        assert!(root_id.len() < 0xfd, "fixture rootId stays a 1-byte varstr");
        ep.push(root_id.len() as u8);
        ep.extend_from_slice(root_id.as_bytes());
    }

    let n_out = output.is_some() as u8;
    let mut raw = Vec::new();
    // n32bitVersion packs nVersion (low 16) | nType (high 16) into ONE u32.
    let n32 = 3u32 | (8u32 << 16);
    raw.extend_from_slice(&n32.to_le_bytes());
    raw.push(0); // 0 inputs
    raw.push(n_out); // outputs
    if let Some(script) = &output {
        raw.extend_from_slice(&0i64.to_le_bytes()); // value (asset txs pay 0 RTM)
        assert!(script.len() < 0xfd, "fixture script stays a 1-byte varint");
        raw.push(script.len() as u8);
        raw.extend_from_slice(script);
    }
    raw.extend_from_slice(&0u32.to_le_bytes()); // nLockTime
    assert!(ep.len() < 0xfd, "fixture payload stays a 1-byte varint");
    raw.push(ep.len() as u8); // vExtraPayload length
    raw.extend_from_slice(&ep);
    raw
}

/// One output's script for `derive_height` (a P2PKH paying a fixed hash).
fn derive_output_script() -> Vec<u8> {
    let mut s = vec![0x76, 0xa9, 0x14];
    s.extend_from_slice(&[0x77u8; 20]);
    s.extend_from_slice(&[0x88, 0xac]);
    s
}

/// One NewAsset under test: raw bytes whose sha256d IS the asset id,
/// placed in a 4-leaf fake block tree (txid at position 2) with the
/// header held at height 5.
struct Fixture {
    raw: Vec<u8>,
    id_hex: String,
    store: Store,
    anchor: CheckpointAnchor,
    height: u64,
    branch: Vec<Hash256>,
}

fn fixture(name: &str, decimals: u8, unique: bool, reference_hash: &str) -> Fixture {
    let raw = new_asset_raw(name, decimals, unique, reference_hash);
    let txid = raw_tx_id(&raw);
    let leaves = [h(1), h(2), txid, h(4)];
    let branch = branch_for(&leaves, 2);
    let root = merkle_root(&leaves);
    let height = 5u64;
    let store = Store {
        base: 3,
        tip: 10,
        map: BTreeMap::new(),
    }
    .hold(height, header_with(root));
    Fixture {
        raw,
        id_hex: txid.to_display_hex(),
        store,
        anchor: CheckpointAnchor {
            height: 100,
            root: h(99),
        },
        height,
        branch,
    }
}

/// P4F-5 fixture: a NewAsset with the full tail (isRoot/rootId) and one
/// output, in a 4-leaf tree (txid at position 1) with the header held at
/// height 5 — for the direct-`resolve` tests (the on-disk SpvRuntime
/// tests build the same tree into a real [`Store`]).
struct TailFixture {
    raw: Vec<u8>,
    id_hex: String,
    store: Store,
    anchor: CheckpointAnchor,
    height: u64,
    branch: Vec<Hash256>,
    /// The fake block's merkle root (for the on-disk header store).
    root: Hash256,
}

fn tail_fixture(
    name: &str,
    decimals: u8,
    unique: bool,
    reference_hash: &str,
    is_root: bool,
    root_id: Option<&str>,
) -> TailFixture {
    let raw = new_asset_tail_raw(
        name,
        decimals,
        unique,
        reference_hash,
        100,
        is_root,
        root_id,
        Some(derive_output_script()),
    );
    let txid = raw_tx_id(&raw);
    let leaves = [h(1), txid, h(3), h(4)];
    let branch = branch_for(&leaves, 1);
    let root = merkle_root(&leaves);
    let height = 5u64;
    let store = Store {
        base: 3,
        tip: 10,
        map: BTreeMap::new(),
    }
    .hold(height, header_with(root));
    TailFixture {
        raw,
        id_hex: txid.to_display_hex(),
        store,
        anchor: CheckpointAnchor {
            height: 100,
            root: h(99),
        },
        height,
        branch,
        root,
    }
}

fn merkle_reply(id: u64, block_height: u64, pos: u64, merkle: &[Hash256]) -> String {
    json!({
        "id": id,
        "result": {
            "block_height": block_height,
            "pos": pos,
            "merkle": merkle.iter().map(|m| m.to_display_hex()).collect::<Vec<_>>(),
        },
    })
    .to_string()
}

/// A `scripthash.get_history` reply: one mined entry for `txid_hex` at
/// `height` (display hex — the decoder reverses it into wire bytes).
fn history_reply(id: u64, txid_hex: &str, height: u64) -> String {
    json!({
        "id": id,
        "result": [{ "tx_hash": txid_hex, "height": height }],
    })
    .to_string()
}

fn raw_reply(id: u64, raw: &[u8]) -> String {
    json!({ "id": id, "result": hex(raw) }).to_string()
}

/// The rung-2 happy-path replies, in request order: raw (the resolver's
/// own get) → merkle (the proof) → raw (the proof's re-hash).
fn replies_ok(f: &Fixture) -> Vec<String> {
    vec![
        raw_reply(1, &f.raw),
        merkle_reply(2, f.height, 2, &f.branch),
        raw_reply(3, &f.raw),
    ]
}

/// The rung-2 replies with a tampered branch (one flipped sibling).
fn replies_tampered(f: &Fixture) -> Vec<String> {
    let mut bad = f.branch.clone();
    *bad.last_mut().unwrap() = h(0xA5); // a sibling that is not in the tree
    vec![
        raw_reply(1, &f.raw),
        merkle_reply(2, f.height, 2, &bad),
        raw_reply(3, &f.raw),
    ]
}

fn fresh_db(tag: &str) -> (WalletDb, std::path::PathBuf) {
    let dir = rl_store::testing::temp_dir(tag);
    let path = dir.join("wallet.sqlite");
    (WalletDb::create(&path).expect("wallet db"), path)
}

// ---------------------------------------------------------------------------
// decision 1 — the ladder, rung by rung
// ---------------------------------------------------------------------------

/// A proven NewAsset tx gives `verified` decimals: rung 2 answers, the
/// head is decoded out of the payload, and the proof is checked against
/// our held header via A1-2's verifier.
#[tokio::test]
async fn proven_new_asset_gives_verified_decimals() {
    let f = fixture("TESTCOIN", 4, true, "QmTestRef");
    let (mut client, mut rx) = client_with(replies_ok(&f)).await;
    let (db, _dir) = fresh_db("am1");

    let res = resolve(
        db.conn(),
        Some(&mut client),
        Some(&f.store),
        &f.anchor,
        None,
        Some(f.height),
        &f.id_hex,
    )
    .await
    .expect("resolves");
    assert!(!res.from_cache, "nothing was cached yet");
    assert_eq!(res.meta.source, MetaSource::Verified);
    assert_eq!(res.meta.asset_id, f.id_hex);
    assert_eq!(res.meta.name, "TESTCOIN");
    assert_eq!(res.meta.decimals, Some(4));
    assert!(res.meta.unique);
    assert_eq!(res.meta.reference_hash.as_deref(), Some("QmTestRef"));
    assert_eq!(
        res.meta.meta(),
        Some(AssetMeta {
            name: "TESTCOIN".into(),
            decimals: 4,
            unique: true,
        })
    );

    // The ladder really ran rung 2: get raw → get_merkle (height 5).
    let r1 = take_request(&mut rx).await;
    assert_eq!(r1["method"], "blockchain.transaction.get");
    assert_eq!(r1["params"][0], f.id_hex);
    let r2 = take_request(&mut rx).await;
    assert_eq!(r2["method"], "blockchain.transaction.get_merkle");
    assert_eq!(r2["params"][0], f.id_hex);
    assert_eq!(r2["params"][1], 5);
}

/// A tampered proof is refused by A1-2's verifier and the ladder falls
/// through to the configured explorer → `unverified` (never proven).
#[tokio::test]
async fn tampered_proof_falls_through_to_explorer_unverified() {
    let f = fixture("TESTCOIN", 4, true, "QmTestRef");
    let (mut client, mut rx) = client_with(replies_tampered(&f)).await;
    let addr = spawn_explorer(explorer_body("TESTCOIN", 4, true, "QmTestRef")).await;
    let svc = ServiceClient::new(None, Default::default()).expect("service client");
    let ex = Explorer::new(format!("http://{addr}"), &svc);
    let (db, _dir) = fresh_db("am2");

    let res = resolve(
        db.conn(),
        Some(&mut client),
        Some(&f.store),
        &f.anchor,
        Some(&ex),
        Some(f.height),
        &f.id_hex,
    )
    .await
    .expect("resolves");
    assert!(!res.from_cache);
    assert_eq!(res.meta.source, MetaSource::Unverified);
    assert_eq!(res.meta.name, "TESTCOIN");
    assert_eq!(res.meta.decimals, Some(4));
    assert!(res.meta.unique);
    assert_eq!(res.meta.reference_hash.as_deref(), Some("QmTestRef"));

    // Rung 2 was attempted and refused (get + get_merkle were sent).
    let r1 = take_request(&mut rx).await;
    assert_eq!(r1["method"], "blockchain.transaction.get");
    let r2 = take_request(&mut rx).await;
    assert_eq!(r2["method"], "blockchain.transaction.get_merkle");
}

/// Same refusal, no explorer configured (the default): the ladder ends
/// at rung 4 — the raw id only.
#[tokio::test]
async fn tampered_proof_without_explorer_falls_to_raw() {
    let f = fixture("TESTCOIN", 4, true, "QmTestRef");
    let (mut client, _rx) = client_with(replies_tampered(&f)).await;
    let (db, _dir) = fresh_db("am3");

    let res = resolve(
        db.conn(),
        Some(&mut client),
        Some(&f.store),
        &f.anchor,
        None,
        Some(f.height),
        &f.id_hex,
    )
    .await
    .expect("resolves");
    assert!(!res.from_cache);
    assert_eq!(res.meta.source, MetaSource::Raw);
    assert_eq!(res.meta.asset_id, f.id_hex);
    assert!(res.meta.name.is_empty());
    assert_eq!(res.meta.decimals, None, "no decimals → sends stay disabled");
    assert!(!res.meta.unique);
    assert!(res.meta.reference_hash.is_none());
    assert!(res.meta.meta().is_none());
}

/// Rung 2 without a caller-supplied height: the raw tx is fetched (so
/// the head can be decoded) and the height is derived from the first
/// output's `get_history` — a tx with NO outputs has nothing to look up,
/// so rung 2 stops after that ONE request and the ladder falls through
/// to the configured explorer (`unverified`).
#[tokio::test]
async fn rung2_fetches_raw_then_skips_when_no_outputs() {
    let f = fixture("TESTCOIN", 4, true, "QmTestRef");
    // Valid proven replies WOULD yield `verified` if rung 2 ran to its
    // proof — but the fixture tx has no outputs, so it stops after the
    // raw fetch.
    let (mut client, mut rx) = client_with(replies_ok(&f)).await;
    let addr = spawn_explorer(explorer_body("TESTCOIN", 4, true, "QmTestRef")).await;
    let svc = ServiceClient::new(None, Default::default()).expect("service client");
    let ex = Explorer::new(format!("http://{addr}"), &svc);
    let (db, _dir) = fresh_db("am-hnone");

    let res = resolve(
        db.conn(),
        Some(&mut client),
        Some(&f.store),
        &f.anchor,
        Some(&ex),
        None, // no height, no outputs → rung 2 stops after the raw fetch
        &f.id_hex,
    )
    .await
    .expect("resolves");

    // Exactly one request left: the raw fetch. No history (no outputs),
    // no merkle (no height).
    let r1 = take_request(&mut rx).await;
    assert_eq!(r1["method"], "blockchain.transaction.get");
    tokio::time::timeout(Duration::from_millis(300), rx.recv())
        .await
        .expect_err("only the raw fetch may leave the process");
    // Fell through to the configured explorer (rung 3).
    assert!(!res.from_cache);
    assert_eq!(res.meta.source, MetaSource::Unverified);
    assert_eq!(res.meta.name, "TESTCOIN");
    assert_eq!(res.meta.decimals, Some(4));
}

/// A raw tx whose sha256d is NOT the claimed id is refused by the verifier:
/// rung 2 never reports a tx it cannot confirm IS the claimed one (the raw
/// re-hash guard in [`rl_electrum::verify_raw_tx_id`]).
#[tokio::test]
async fn verify_raw_tx_id_rejects_a_mismatched_id() {
    let raw = new_asset_raw("TESTCOIN", 4, true, "QmTestRef");
    let real = raw_tx_id(&raw);
    let other = Hash256::of(&[0xffu8; 32]); // a hash different from `real`
    assert_ne!(other, real);
    assert!(
        verify_raw_tx_id(&raw, &other).is_err(),
        "a raw tx hashing to a different id must be rejected"
    );
    // Sanity: the correct id verifies (the guard is a check, not a veto).
    assert!(verify_raw_tx_id(&raw, &real).is_ok());
}

/// The fetched raw tx is not a NewAsset (type 8) → rung 2 aborts before
/// the proof and the ladder ends at `raw`.
#[tokio::test]
async fn raw_that_is_not_a_new_asset_falls_to_raw() {
    let raw = plain_raw();
    let txid = raw_tx_id(&raw);
    let id_hex = txid.to_display_hex();
    let (mut client, mut rx) = client_with(vec![raw_reply(1, &raw)]).await;
    let f = fixture("UNUSED", 0, false, ""); // just for the header store/anchor
    let (db, _dir) = fresh_db("am4");

    let res = resolve(
        db.conn(),
        Some(&mut client),
        Some(&f.store),
        &f.anchor,
        None,
        Some(f.height),
        &id_hex,
    )
    .await
    .expect("resolves");
    assert_eq!(res.meta.source, MetaSource::Raw);

    // Only the get was requested; no merkle (rung 2 aborted before proof).
    let r1 = take_request(&mut rx).await;
    assert_eq!(r1["method"], "blockchain.transaction.get");
}

/// An id that is not a 64-hex txid is a typed error, not a ladder fall.
#[tokio::test]
async fn invalid_asset_id_is_typed() {
    let (db, _dir) = fresh_db("am5");
    let anchor = CheckpointAnchor {
        height: 0,
        root: h(9),
    };
    let e = resolve(db.conn(), None, None, &anchor, None, None, "zz")
        .await
        .expect_err("short id");
    assert_eq!(e, rl_core::asset_meta::AssetMetaError::InvalidAssetId);
    let e = resolve(db.conn(), None, None, &anchor, None, None, &"g".repeat(64))
        .await
        .expect_err("non-hex id");
    assert_eq!(e, rl_core::asset_meta::AssetMetaError::InvalidAssetId);
}

// ---------------------------------------------------------------------------
// decision 1 — the cache: persistence, short-circuit, monotone writes
// ---------------------------------------------------------------------------

/// The cache (migration 4) survives a restart, and a cached row
/// short-circuits the ladder without a request (rung 1).
#[tokio::test]
async fn cache_survives_restart_and_short_circuits() {
    let dir = rl_store::testing::temp_dir("am-restart");
    let path = dir.join("wallet.sqlite");
    let f = fixture(
        "NODEX",
        0,
        true,
        "QmWkhq4xH9FTbsHep79f61AVhJE6SNgQ2ovrhxCNxzq5BP",
    );

    // First run: rung 2 resolves and caches the verified row.
    {
        let (mut client, _rx) = client_with(replies_ok(&f)).await;
        let db = WalletDb::create(&path).expect("wallet db");
        assert_eq!(
            db.current_version().unwrap(),
            rl_store::migrations::latest_version(),
            "migrations applied (asset meta is #4)"
        );
        let res = resolve(
            db.conn(),
            Some(&mut client),
            Some(&f.store),
            &f.anchor,
            None,
            Some(f.height),
            &f.id_hex,
        )
        .await
        .expect("resolves");
        assert_eq!(res.meta.source, MetaSource::Verified);
        drop(db); // the "restart"
    }

    // Second "process": the row is back.
    let db = WalletDb::open(&path).expect("reopens");
    assert_eq!(
        db.current_version().unwrap(),
        rl_store::migrations::latest_version()
    );
    let row = cache_get(db.conn(), &f.id_hex)
        .expect("cache read")
        .expect("row survives the restart");
    assert_eq!(row.source, MetaSource::Verified);
    assert_eq!(row.name, "NODEX");
    assert_eq!(row.decimals, Some(0));
    assert!(row.unique);
    assert_eq!(
        row.reference_hash.as_deref(),
        Some("QmWkhq4xH9FTbsHep79f61AVhJE6SNgQ2ovrhxCNxzq5BP")
    );

    // Rung 1: the cached row answers with no reply-carrying server — any
    // rung-2 attempt would sit on a read timeout and land on `raw`.
    let (mut client, mut rx) = client_with(Vec::new()).await;
    let res = resolve(
        db.conn(),
        Some(&mut client),
        Some(&f.store),
        &f.anchor,
        None,
        Some(f.height),
        &f.id_hex,
    )
    .await
    .expect("resolves");
    assert!(res.from_cache, "the cache short-circuits the ladder");
    assert_eq!(res.meta.source, MetaSource::Verified);
    assert_eq!(res.meta.decimals, Some(0));
    // No request may have left the process on a cache hit.
    tokio::time::timeout(Duration::from_millis(300), rx.recv())
        .await
        .expect_err("a request was sent on a cache hit");
}

/// Fable 024: a cached `raw` row no longer short-circuits the ladder.
/// The next retry reaches the network — a scripted Electrum that
/// proves the asset gives a `Verified` row (upgrading the `raw` row in
/// place), and the server actually got a request: the old rung 1 would
/// have answered from the `raw` row and sent none.
#[tokio::test]
async fn cached_raw_row_reverifies_when_electrum_proves() {
    let f = fixture(
        "NODEX",
        0,
        true,
        "QmWkhq4xH9FTbsHep79f61AVhJE6SNgQ2ovrhxCNxzq5BP",
    );
    let (db, _dir) = fresh_db("am-reraw");
    // The residue of one failed lookup: a `raw` row in the cache.
    cache_upsert(db.conn(), &CachedMeta::raw(&f.id_hex)).expect("seed raw");
    let (mut client, mut rx) = client_with(replies_ok(&f)).await;
    let res = resolve(
        db.conn(),
        Some(&mut client),
        Some(&f.store),
        &f.anchor,
        None,
        Some(f.height),
        &f.id_hex,
    )
    .await
    .expect("resolves");
    assert!(!res.from_cache, "a raw row must not answer at rung 1");
    assert_eq!(res.meta.source, MetaSource::Verified);
    assert_eq!(res.meta.decimals, Some(0));
    // The ladder really went to the network: rung 2's own get. (A
    // rung-1 mutant that answered from the `raw` row would send none —
    // the timeout turns that into a clean red.)
    let req = tokio::time::timeout(Duration::from_secs(5), take_request(&mut rx))
        .await
        .expect("the server got a request: a raw row must not short-circuit");
    assert_eq!(req["method"], "blockchain.transaction.get");
    // The rank-monotone upsert upgraded the row in place.
    let row = cache_get(db.conn(), &f.id_hex)
        .expect("cache read")
        .expect("row");
    assert_eq!(row.source, MetaSource::Verified, "raw upgraded to verified");
    assert_eq!(row.name, "NODEX");
}

/// Writes are rank-monotone: a weaker source never downgrades a row a
/// stronger source filled; upgrades are allowed.
#[test]
fn upsert_is_rank_monotone() {
    let (db, _dir) = fresh_db("am-rank");
    let conn = db.conn();
    let id_v = "ab".repeat(32);
    let id_u = "cd".repeat(32);

    let verified = CachedMeta {
        asset_id: id_v.clone(),
        name: "VERIFIED".into(),
        decimals: Some(2),
        unique: false,
        reference_hash: None,
        source: MetaSource::Verified,
    };
    cache_upsert(conn, &verified).expect("insert");
    // A raw resolution must not clobber the verified row…
    cache_upsert(conn, &CachedMeta::raw(&id_v)).expect("raw over verified");
    assert_eq!(
        cache_get(conn, &id_v).expect("read").unwrap().source,
        MetaSource::Verified
    );
    // …and neither can an unverified one.
    let unverified = CachedMeta {
        asset_id: id_v.clone(),
        name: "STALE".into(),
        decimals: Some(6),
        unique: false,
        reference_hash: None,
        source: MetaSource::Unverified,
    };
    cache_upsert(conn, &unverified).expect("unverified over verified");
    let got = cache_get(conn, &id_v).expect("read").expect("row");
    assert_eq!(got.source, MetaSource::Verified);
    assert_eq!(got.name, "VERIFIED", "no downgrade of the value either");
    assert_eq!(got.decimals, Some(2));

    // A raw row may be upgraded by a stronger source.
    cache_upsert(conn, &CachedMeta::raw(&id_u)).expect("insert raw");
    let up = CachedMeta {
        asset_id: id_u.clone(),
        name: "LATER".into(),
        decimals: Some(1),
        unique: true,
        reference_hash: None,
        source: MetaSource::Unverified,
    };
    cache_upsert(conn, &up).expect("upgrade");
    let got = cache_get(conn, &id_u).expect("read").expect("row");
    assert_eq!(got.source, MetaSource::Unverified);
    assert_eq!(got.name, "LATER");
}

// ---------------------------------------------------------------------------
// decision 3 — Core::asset_meta_source reads the cache (P4-B3-2 consumes
// it to refuse assets whose decimals are not verified)
// ---------------------------------------------------------------------------

/// `Core` keeps one process-wide runtime slot, so the Core tests take
/// the live lock (chainlock_live pattern, as in tests/queries.rs).
static LIVE_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

async fn lock() -> tokio::sync::MutexGuard<'static, ()> {
    LIVE_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

fn fresh_dir(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!("rl-assetmeta-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn core_config(data_dir: std::path::PathBuf) -> CoreConfig {
    CoreConfig {
        data_dir,
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: vec![],
        paranoid: false,
    }
}

/// Without a wallet there is no cache to read: `None` (a typed empty,
/// not a panic).
#[tokio::test]
async fn asset_meta_source_without_wallet_is_none() {
    let _g = lock().await;
    let core = CoreOnly::new(
        Core::start(core_config(fresh_dir("am-nw"))).unwrap_or_else(|e| panic!("Core::start: {e}")),
    );
    assert_eq!(core.asset_meta_source(&"ab".repeat(32)).await, None);
    core.stop();
}

/// With a wallet: a cached `verified` row is reported for its id, an
/// unresolved id stays `None`, and `assets()` keeps working (no held
/// coins → no balances).
#[tokio::test]
async fn asset_meta_source_reads_the_cache() {
    let _g = lock().await;
    let dir = fresh_dir("am-wallet");
    let core = CoreOnly::new(
        Core::start(core_config(dir.clone())).unwrap_or_else(|e| panic!("Core::start: {e}")),
    );
    core.create_wallet(CreateWallet {
        name: "w".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        passphrase: None,
    })
    .await
    .unwrap_or_else(|e| panic!("create_wallet: {e}"));

    let id = "ab".repeat(32);
    {
        let db = WalletDb::open(dir.join("regtest").join("wallets").join("w.sqlite"))
            .expect("wallet db");
        cache_upsert(
            db.conn(),
            &CachedMeta {
                asset_id: id.clone(),
                name: "NODEX".into(),
                decimals: Some(0),
                unique: true,
                reference_hash: Some("QmWkhq4xH9FTbsHep79f61AVhJE6SNgQ2ovrhxCNxzq5BP".into()),
                source: MetaSource::Verified,
            },
        )
        .expect("upsert");
    }

    assert_eq!(
        core.asset_meta_source(&id).await,
        Some(MetaSource::Verified)
    );
    assert_eq!(core.asset_meta_source(&"cd".repeat(32)).await, None);
    // No held asset coins: no balances (P4-B3-2's draft_asset_send will
    // feed the ladder for assets actually held).
    assert!(core.assets().await.is_empty());
    core.stop();
}

// ---------------------------------------------------------------------------
// P4F-5 — the sync-side wiring: `SpvRuntime::resolve_held_assets` takes an
// empty `asset_meta` table to `Verified` rows for every held asset (the
// precondition `draft_asset_send`'s verified-only gate reads), the height
// falls out of the first output's `get_history`, sub-assets store
// `ROOT|sub` (finding 008), and Electrum off means zero connections.
// ---------------------------------------------------------------------------

/// The rung-2 replies for one held asset, in the order the step sends
/// them (height `None` → derive): raw, first-output history, merkle at
/// the derived height, raw re-fetch.
fn step_replies(f: &TailFixture) -> Vec<String> {
    vec![
        raw_reply(1, &f.raw),
        history_reply(2, &f.id_hex, f.height),
        merkle_reply(3, f.height, 1, &f.branch),
        raw_reply(4, &f.raw),
    ]
}

/// A side whose phases are all no-ops (the unit-test NullSide shape): the
/// resolve step never drives phases.
struct NullSide;

impl SpvSide for NullSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        Ok(HeaderPhase {
            tip: 5,
            hash: h(5),
            pow_verified_through: 5,
            forked_at: None,
            peers: 0,
            agreed: true,
        })
    }

    fn sml(&self, tip: u64) -> Result<u64, SpvError> {
        Ok(tip)
    }

    fn sporks(&self) -> Result<(), SpvError> {
        Ok(())
    }

    fn chainlock(&self, _tip: u64) -> Result<ClPhase, SpvError> {
        Ok(ClPhase {
            chainlocked_height: None,
            live: false,
        })
    }

    fn scan(&self, _watch: &WatchSet, _start: u64) -> Result<ScanPhase, SpvError> {
        Ok(ScanPhase {
            scanned: 0,
            events: Vec::new(),
            withheld: Vec::new(),
        })
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Ok(MempoolPhase { events: Vec::new() })
    }

    fn pump(&self) -> Vec<SpvEvent> {
        Vec::new()
    }

    fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
        Ok(())
    }
}

/// A disposable on-disk `Store` (base 0) with headers 0..=`top`; the
/// header at `root_height` carries merkle root `root`, so a proof checked
/// at that height binds to this store.
fn disk_store(tag: &str, root: Hash256, top: u64, root_height: u64) -> PathBuf {
    let dir = fresh_dir(tag).join("headers");
    std::fs::create_dir_all(&dir).unwrap();
    {
        let mut store = ChainStore::open_cold(&dir, 0).expect("cold open");
        let mut prev = BlockHash::ZERO;
        for h in 0..=top {
            let header = BlockHeader {
                version: 4,
                prev_block: prev,
                merkle_root: if h == root_height {
                    root
                } else {
                    Hash256::of(&(h + 1).to_le_bytes())
                },
                time: 1_700_000_000,
                bits: 0x2000_1fff,
                nonce: h as u32,
            };
            store.append(&header).expect("append links");
            prev = header.hash();
        }
        store.close().expect("chain flushes");
    }
    dir
}

/// A full P2PKH script (`76 a9 14 <20> 88 ac`).
fn p2pkh_script(h: [u8; 20]) -> Vec<u8> {
    let mut s = vec![0x76, 0xa9, 0x14];
    s.extend_from_slice(&h);
    s.extend_from_slice(&[0x88, 0xac]);
    s
}

fn p2pkh_addr(h: [u8; 20]) -> String {
    Address::p2pkh(Hash160::from_stored(h)).display(&Params::REGTEST)
}

/// An asset-transfer output script paying `h` a fungible amount of
/// `asset_id` (spec 06: `rtm` marker, varstr id, 1-byte `is_unique`,
/// 8-byte LE `nAmount`) — short push when ≤ 75 bytes, OP_PUSHDATA1
/// otherwise (the 64-hex id makes the message 77 bytes).
fn asset_script(h: [u8; 20], asset_id: &str, n_coins: u64) -> Vec<u8> {
    let mut msg = Vec::new();
    msg.extend_from_slice(b"rtm");
    msg.push(asset_id.len() as u8);
    msg.extend_from_slice(asset_id.as_bytes());
    msg.push(0); // is_unique
    msg.extend_from_slice(&(n_coins as i64 * 100_000_000).to_le_bytes()); // nAmount
    let mut s = p2pkh_script(h);
    s.push(0xBC); // OP_ASSET_ID
    if msg.len() <= 75 {
        s.push(msg.len() as u8);
    } else {
        s.push(0xBD); // OP_PUSHDATA1
        s.push(msg.len() as u8);
    }
    s.extend_from_slice(&msg);
    s.push(0x75); // OP_DROP
    s
}

/// A single-output tx paying one asset coin (0 RTM) to `script`.
fn asset_tx(script: &[u8]) -> rl_primitives::tx::RawTx {
    let mut raw = Vec::new();
    raw.extend_from_slice(&1u32.to_le_bytes()); // version 1, type 0
    raw.push(1); // one input
    raw.extend_from_slice(&[0xAAu8; 32]); // prev txid
    raw.extend_from_slice(&0u32.to_le_bytes()); // vout 0
    raw.push(0); // empty scriptSig
    raw.extend_from_slice(&0xFFFFFFFFu32.to_le_bytes()); // sequence
    raw.push(1); // one output
    raw.extend_from_slice(&0i64.to_le_bytes()); // value
    raw.push(script.len() as u8);
    raw.extend_from_slice(script);
    raw.extend_from_slice(&0u32.to_le_bytes()); // nLockTime
    let tx: rl_primitives::tx::RawTx =
        rl_primitives::tx::RawTx::decode(&mut rl_primitives::encoding::Decoder::new(&raw))
            .expect("decodes");
    tx
}

/// A regtest wallet holding ONE confirmed, selectable asset coin of
/// `asset_id` (seen by 2 peers, mined at `height`): its external address
/// receives the coin, so the ledger credits it. Returns the ledger and
/// the db path (the resolver's cache file).
fn wallet_with_asset_coin(tag: &str, asset_id: &str, height: u64) -> (Ledger, PathBuf) {
    let dir = fresh_dir(tag);
    let path = dir.join("wallet.sqlite");
    let ext = [0x51u8; 20];
    let chg = [0x52u8; 20];
    let mut l = Ledger::create(&path, Params::REGTEST).unwrap();
    let conn = l.db().conn();
    conn.execute(
        "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
        rusqlite::params![p2pkh_addr(ext)],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 1, 0, ?1)",
        rusqlite::params![p2pkh_addr(chg)],
    )
    .unwrap();
    let tx = asset_tx(&asset_script(ext, asset_id, 5));
    l.apply(&LedgerEvent::SeenUnconfirmed {
        tx: tx.clone(),
        peers: 2,
    })
    .unwrap();
    l.apply(&LedgerEvent::Mined {
        tx,
        height,
        block_hash: Hash256::of(&[height as u8; 32]),
    })
    .unwrap();
    (l, path)
}

/// A `SpvRuntime` (NullSide) holding `ledger`, pointed at `chain_dir`,
/// with Electrum on (one scripted server) — the exact shape `ensure_spv`
/// builds before the mempool phase calls `resolve_held_assets`.
fn resolve_runtime(ledger: Ledger, chain_dir: PathBuf, server: String) -> SpvRuntime {
    let (ev_tx, _ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    SpvRuntime::new(
        Chain::Regtest,
        Arc::new(NullSide),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_chain_dir(chain_dir)
    .with_electrum(Some(ElectrumConfig {
        servers: vec![server],
        socks5: None,
    }))
}

/// Finding 004's test: the wallet holds one asset coin, the `asset_meta`
/// table is empty, the sync-side step runs — the ladder (height derived
/// from the first output's history, proven against the held header) ends
/// in a `Verified` row, and the send gate's read (`cache_get` → source)
/// now passes. Mutation guard: un-wire the step (drop the
/// `resolve_held_assets` call) and the row never appears.
#[tokio::test]
async fn sync_step_wires_the_resolver_empty_table_to_verified() {
    let f = tail_fixture("TESTCOIN", 8, false, "QmTestRef", true, None);
    let (addr, mut rx) = spawn_scripted(step_replies(&f)).await;
    let (ledger, wallet_path) = wallet_with_asset_coin("p4f5-step", &f.id_hex, f.height);
    let chain_dir = disk_store("p4f5-step-chain", f.root, f.height, f.height);
    let mut rt = resolve_runtime(ledger, chain_dir, format!("127.0.0.1:{}", addr.port()));

    // The step blocks its own current-thread runtime; run it on the
    // blocking pool so the scripted server (this runtime's task) keeps
    // answering while the client talks to it.
    let resolved = tokio::task::spawn_blocking(move || rt.resolve_held_assets())
        .await
        .expect("resolve");
    assert_eq!(resolved, 1, "the held asset gains a Verified row");

    // Request order the step sent: raw → first-output history → merkle
    // at the derived height (5) → raw re-fetch.
    let r1 = take_request(&mut rx).await;
    assert_eq!(r1["method"], "blockchain.transaction.get");
    assert_eq!(r1["params"][0], f.id_hex);
    let r2 = take_request(&mut rx).await;
    assert_eq!(r2["method"], "blockchain.scripthash.get_history");
    let r3 = take_request(&mut rx).await;
    assert_eq!(r3["method"], "blockchain.transaction.get_merkle");
    assert_eq!(r3["params"][1], f.height);
    let r4 = take_request(&mut rx).await;
    assert_eq!(r4["method"], "blockchain.transaction.get");

    // The gate's read, through a fresh connection (a new "process").
    let db = WalletDb::open(&wallet_path).expect("wallet db");
    let row = cache_get(db.conn(), &f.id_hex)
        .expect("cache read")
        .expect("the step wrote a row");
    assert_eq!(row.source, MetaSource::Verified);
    assert_eq!(row.name, "TESTCOIN");
    assert_eq!(row.decimals, Some(8), "decimals verified → sends unblocked");
}

/// Electrum off: the same held asset, but `resolve_held_assets` must not
/// connect anywhere — a listening server sees zero connections.
#[tokio::test]
async fn electrum_off_never_contacts_a_server() {
    let f = tail_fixture("TESTCOIN", 8, false, "QmTestRef", true, None);
    let (ledger, _wallet_path) = wallet_with_asset_coin("p4f5-off", &f.id_hex, f.height);
    let chain_dir = disk_store("p4f5-off-chain", f.root, f.height, f.height);

    // A plain listener counting incoming connections.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let count = Arc::new(AtomicU32::new(0));
    let count_task = count.clone();
    tokio::spawn(async move {
        // Accept and immediately drop each connection: the count is the
        // point (the step must not open ANY socket with Electrum off).
        while listener.accept().await.is_ok() {
            count_task.fetch_add(1, Ordering::SeqCst);
        }
    });
    // NB: the listener moves into the task; no client may reach it.

    let (ev_tx, _ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(NullSide),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_chain_dir(chain_dir)
    .with_electrum(None); // electrum off
    let resolved = tokio::task::spawn_blocking(move || rt.resolve_held_assets())
        .await
        .expect("resolve");
    assert_eq!(resolved, 0, "nothing resolves with Electrum off");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        count.load(Ordering::SeqCst),
        0,
        "Electrum off must not open a connection"
    );
}

/// Fable 024: a cached `raw` row with Electrum failing stays `raw` (a
/// failed retry neither downgrades nor fabricates), and the step's
/// warning is one plain sentence per asset per session — the exact
/// "Could not verify metadata for asset …" text, with no
/// `Resolution {` / `CachedMeta` `Debug` dump — and a later retry (the
/// throttle elapsed) that fails again warns nothing a second time.
#[tokio::test]
async fn cached_raw_row_with_failing_electrum_stays_raw_and_warns_plainly() {
    let f = tail_fixture("TESTCOIN", 8, false, "QmTestRef", true, None);
    let (ledger, wallet_path) = wallet_with_asset_coin("p5f24a-raw", &f.id_hex, f.height);
    // The residue of one failed lookup: a `raw` row in the wallet db.
    {
        let db = WalletDb::open(&wallet_path).expect("wallet db");
        cache_upsert(db.conn(), &CachedMeta::raw(&f.id_hex)).expect("seed raw");
    }
    let chain_dir = disk_store("p5f24a-raw-chain", f.root, f.height, f.height);
    // Electrum answers its one request with a JSON-RPC error — rung 2
    // refuses, rung 3 is unconfigured, rung 4 yields `raw`.
    let err_reply = json!({
        "id": 1,
        "error": { "code": -32603, "message": "electrum down" },
    })
    .to_string();
    let addr = spawn_scripted_many(vec![err_reply]).await;
    // A wall clock the test can advance past the 10-minute throttle.
    let clock = Arc::new(AtomicU64::new(1_700_000_000));
    let (ev_tx, mut ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let rt_clock = clock.clone();
    let rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(NullSide),
        None,
        ev_tx,
        Box::new(move || rt_clock.load(Ordering::SeqCst)),
        Some(ledger),
    )
    .with_chain_dir(chain_dir)
    .with_electrum(Some(ElectrumConfig {
        servers: vec![format!("127.0.0.1:{}", addr.port())],
        socks5: None,
    }));

    // Two retries on the same runtime (one session): the first at
    // t=0, the second after the throttle elapses.
    let rt = Arc::new(std::sync::Mutex::new(rt));
    let (r1, r2) = {
        let rt = rt.clone();
        let clock = clock.clone();
        tokio::task::spawn_blocking(move || {
            let first = rt.lock().expect("rt").resolve_held_assets();
            clock.store(1_700_000_000 + 600, Ordering::SeqCst);
            let second = rt.lock().expect("rt").resolve_held_assets();
            (first, second)
        })
        .await
        .expect("resolve")
    };
    assert_eq!(r1, 0, "a failing Electrum verifies nothing");
    assert_eq!(r2, 0, "the retry fails too");

    // Exactly one warning arrives: the plain sentence, nothing else.
    let msg = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ev_rx.recv().await {
                Ok(Event::Warning(CoreWarning::Message(m))) => return m,
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(e) => panic!("event channel closed: {e}"),
            }
        }
    })
    .await
    .expect("no warning within 5s");
    let short = f.id_hex.chars().take(8).collect::<String>();
    assert_eq!(
        msg,
        format!("Could not verify metadata for asset {short}… — will retry")
    );
    assert!(!msg.contains("Resolution {"), "no Debug dump of Resolution");
    assert!(!msg.contains("CachedMeta"), "no Debug dump of CachedMeta");
    // The second (throttle-elapsed) retry warned nothing again — one
    // warning per asset per session.
    tokio::time::timeout(Duration::from_millis(500), ev_rx.recv())
        .await
        .expect_err("a second warning arrived in the same session");

    // The row stayed `raw` — the failed retry changed nothing.
    let db = WalletDb::open(&wallet_path).expect("wallet db");
    assert_eq!(
        cache_get(db.conn(), &f.id_hex)
            .expect("cache read")
            .expect("row")
            .source,
        MetaSource::Raw,
        "a failed retry keeps the raw row"
    );
}

/// `height = None` + a tx WITH an output: the height comes out of the
/// first output's `get_history` and the merkle proof is requested AT that
/// height — so the derived height is bound to a held header before the
/// row may be `Verified`.
#[tokio::test]
async fn height_none_derived_from_first_output_history() {
    let f = tail_fixture("TESTCOIN", 4, true, "QmTestRef", true, None);
    let (mut client, mut rx) = client_with(step_replies(&f)).await;
    let (db, _dir) = fresh_db("am-hist");

    let res = resolve(
        db.conn(),
        Some(&mut client),
        Some(&f.store),
        &f.anchor,
        None,
        None, // the step never knows the height
        &f.id_hex,
    )
    .await
    .expect("resolves");
    assert_eq!(res.meta.source, MetaSource::Verified);
    assert_eq!(res.meta.decimals, Some(4));

    // raw → first-output history → merkle at the DERIVED height → raw.
    let r1 = take_request(&mut rx).await;
    assert_eq!(r1["method"], "blockchain.transaction.get");
    let r2 = take_request(&mut rx).await;
    assert_eq!(r2["method"], "blockchain.scripthash.get_history");
    let r3 = take_request(&mut rx).await;
    assert_eq!(r3["method"], "blockchain.transaction.get_merkle");
    assert_eq!(
        r3["params"][1], f.height,
        "the proof binds the derived height"
    );
    let r4 = take_request(&mut rx).await;
    assert_eq!(r4["method"], "blockchain.transaction.get");
}

/// A `get_history` reply one entry over [`MAX_HISTORY_PER_ADDRESS`]: the
/// client refuses the line before parsing it (P6-V40a) — what a busy
/// creating address gets (RAPTOR_LITE's lists 65,293 entries on mainnet).
fn over_cap_history_reply(id: u64, txid_hex: &str) -> String {
    let entries = vec![json!({ "tx_hash": txid_hex, "height": 1 }); MAX_HISTORY_PER_ADDRESS + 1];
    json!({ "id": id, "result": entries }).to_string()
}

/// A verbose `blockchain.transaction.get(txid, true)` reply: Raptoreum
/// Core's getrawtransaction JSON (ElectrumX passes it through), which
/// carries the mined `height`.
fn verbose_reply(id: u64, f: &TailFixture, height: u64) -> String {
    json!({
        "id": id,
        "result": {
            "txid": f.id_hex,
            "hex": hex(&f.raw),
            "height": height,
            "confirmations": 3,
        },
    })
    .to_string()
}

/// P6-X41: rung 2 with the first output's history refused (`history`,
/// id 2) — raw, history, verbose get, the proof at the verbose height,
/// the raw re-fetch. Returns the row and every request sent.
async fn resolve_with_refused_history(
    history: String,
    verbose_height: u64,
    tag: &str,
) -> (CachedMeta, Vec<Value>) {
    let f = tail_fixture("TESTCOIN", 8, false, "QmTestRef", true, None);
    let replies = vec![
        raw_reply(1, &f.raw),
        history,
        verbose_reply(3, &f, verbose_height),
        merkle_reply(4, verbose_height, 1, &f.branch),
        raw_reply(5, &f.raw),
    ];
    let (mut client, mut rx) = client_with(replies).await;
    let (db, _dir) = fresh_db(tag);
    let res = resolve(
        db.conn(),
        Some(&mut client),
        Some(&f.store),
        &f.anchor,
        None,
        None, // the CLI resolve and the sync step never know the height
        &f.id_hex,
    )
    .await
    .expect("resolves");
    // Close the connection: the server sees EOF and forwards every
    // request it read, then the channel ends.
    drop(client);
    let mut reqs = Vec::new();
    while let Some(line) = rx.recv().await {
        reqs.push(serde_json::from_str(&line).expect("request is valid JSON"));
    }
    (res.meta, reqs)
}

/// The first three requests of [`resolve_with_refused_history`]: raw, the
/// first output's history, then the verbose get of the SAME id.
fn assert_raw_history_verbose(reqs: &[Value], id_hex: &str) {
    assert!(
        reqs.len() >= 3,
        "want raw, history, verbose get; got {reqs:?}"
    );
    assert_eq!(reqs[0]["method"], "blockchain.transaction.get");
    assert_eq!(reqs[1]["method"], "blockchain.scripthash.get_history");
    assert_eq!(reqs[2]["method"], "blockchain.transaction.get");
    assert_eq!(
        reqs[2]["params"],
        json!([id_hex, true]),
        "verbose get of the asset id"
    );
}

/// P6-X41 (mainnet-ro asset_resolve, 11-26): the creating address's
/// history is over the client's cap, so before X41 rung 2 ended there
/// and the asset stayed `raw` — no name, no decimals, amounts in raw
/// units, the asset send refused. Now the server's verbose height is
/// tried and proven: `Verified` with the true decimals.
#[tokio::test]
async fn busy_creator_history_over_cap_takes_the_verbose_height() {
    let f = tail_fixture("TESTCOIN", 8, false, "QmTestRef", true, None);
    let (meta, reqs) =
        resolve_with_refused_history(over_cap_history_reply(2, &f.id_hex), f.height, "am-x41-cap")
            .await;
    assert_eq!(
        meta.source,
        MetaSource::Verified,
        "proven at the verbose height"
    );
    assert_eq!(meta.name, "TESTCOIN");
    assert_eq!(meta.decimals, Some(8));
    assert_raw_history_verbose(&reqs, &f.id_hex);
}

/// P6-X41: a server that refuses the history itself (ElectrumX answers a
/// too-large history with an RPC error) takes the same verbose path.
#[tokio::test]
async fn server_refused_history_takes_the_verbose_height() {
    let f = tail_fixture("TESTCOIN", 8, false, "QmTestRef", true, None);
    let refused = json!({
        "id": 2,
        "error": { "code": -32600, "message": "history too large" },
    })
    .to_string();
    let (meta, reqs) = resolve_with_refused_history(refused, f.height, "am-x41-rpc").await;
    assert_eq!(meta.source, MetaSource::Verified);
    assert_eq!(meta.decimals, Some(8));
    assert_raw_history_verbose(&reqs, &f.id_hex);
}

/// P6-X41: the verbose height is untrusted — a height whose header we do
/// not hold (the fixture holds only height 5) cannot be proven, so the
/// row is `raw`, never `verified`.
#[tokio::test]
async fn verbose_height_is_bound_by_the_proof() {
    let f = tail_fixture("TESTCOIN", 8, false, "QmTestRef", true, None);
    let wrong = f.height + 2;
    let (meta, reqs) =
        resolve_with_refused_history(over_cap_history_reply(2, &f.id_hex), wrong, "am-x41-lie")
            .await;
    assert_eq!(
        meta.source,
        MetaSource::Raw,
        "an unproven height never verifies"
    );
    assert!(meta.decimals.is_none());
    assert_raw_history_verbose(&reqs, &f.id_hex);
}

/// Finding 008: a sub-asset (tail `isRoot = 0` + `rootId`) stores as
/// `ROOT|sub` — the root resolved through the same ladder and its name
/// prefixed. The request order is the sub's ladder, then the root's.
#[tokio::test]
async fn sub_asset_stores_root_sub_name() {
    let root_raw = new_asset_tail_raw(
        "ROOTCOIN",
        2,
        false,
        "QmRoot",
        100,
        true,
        None,
        Some(derive_output_script()),
    );
    let root_txid = raw_tx_id(&root_raw);
    let root_id = root_txid.to_display_hex();
    let sub_raw = new_asset_tail_raw(
        "subcoin",
        2,
        false,
        "QmSub",
        100,
        false,
        Some(&root_id),
        Some(derive_output_script()),
    );
    let sub_txid = raw_tx_id(&sub_raw);
    let sub_id = sub_txid.to_display_hex();

    // One block holding both txs: sub at position 1, root at position 2.
    let leaves = [h(1), sub_txid, root_txid, h(4)];
    let branch_sub = branch_for(&leaves, 1);
    let branch_root = branch_for(&leaves, 2);
    let root5 = merkle_root(&leaves);
    let height = 5u64;
    let store = Store {
        base: 3,
        tip: 10,
        map: BTreeMap::new(),
    }
    .hold(height, header_with(root5));
    let anchor = CheckpointAnchor {
        height: 100,
        root: h(99),
    };

    // The sub's ladder, then the root's (the join), in request order.
    let replies = vec![
        raw_reply(1, &sub_raw),
        history_reply(2, &sub_id, height),
        merkle_reply(3, height, 1, &branch_sub),
        raw_reply(4, &sub_raw),
        raw_reply(5, &root_raw),
        history_reply(6, &root_id, height),
        merkle_reply(7, height, 2, &branch_root),
        raw_reply(8, &root_raw),
    ];
    let (mut client, mut rx) = client_with(replies).await;
    let (db, _dir) = fresh_db("am-join");

    let res = resolve(
        db.conn(),
        Some(&mut client),
        Some(&store),
        &anchor,
        None,
        None,
        &sub_id,
    )
    .await
    .expect("resolves");
    assert_eq!(res.meta.source, MetaSource::Verified);
    assert_eq!(res.meta.name, "ROOTCOIN|subcoin", "Core's ROOT|sub name");
    assert_eq!(res.meta.decimals, Some(2));

    // The eight requests: sub raw/history/merkle/raw, then root's.
    let mut methods: Vec<String> = Vec::new();
    for _ in 0..4 {
        let r = take_request(&mut rx).await;
        methods.push(r["method"].as_str().unwrap().to_string());
    }
    assert_eq!(
        methods,
        vec![
            "blockchain.transaction.get",
            "blockchain.scripthash.get_history",
            "blockchain.transaction.get_merkle",
            "blockchain.transaction.get",
        ]
    );
    for i in 0..4u64 {
        let r = take_request(&mut rx).await;
        let expect = [
            "blockchain.transaction.get",
            "blockchain.scripthash.get_history",
            "blockchain.transaction.get_merkle",
            "blockchain.transaction.get",
        ][i as usize];
        assert_eq!(
            r["method"].as_str().unwrap(),
            expect,
            "root ladder request {i}"
        );
    }

    // The root was cached as its own verified row (the join resolved it
    // through the ladder, rung 1 for any later id).
    let root_row = cache_get(db.conn(), &root_id)
        .expect("cache read")
        .expect("the join cached the root");
    assert_eq!(root_row.source, MetaSource::Verified);
    assert_eq!(root_row.name, "ROOTCOIN");
    // …and the stored sub row carries the joined name.
    let sub_row = cache_get(db.conn(), &sub_id)
        .expect("cache read")
        .expect("sub row");
    assert_eq!(sub_row.name, "ROOTCOIN|subcoin");
}

/// A root the ladder CANNOT resolve keeps the bare sub-name (documented
/// deviation: Core would show `|sub` for a root missing from ITS cache —
/// this resolver treats that state as unresolved and says so plainly).
#[tokio::test]
async fn unresolvable_root_keeps_bare_sub_name() {
    let root_id = "ab".repeat(32); // a root the scripted server never serves
    let sub_raw = new_asset_tail_raw(
        "subcoin",
        2,
        false,
        "QmSub",
        100,
        false,
        Some(&root_id),
        Some(derive_output_script()),
    );
    let sub_txid = raw_tx_id(&sub_raw);
    let sub_id = sub_txid.to_display_hex();
    let leaves = [h(1), sub_txid, h(3), h(4)];
    let branch_sub = branch_for(&leaves, 1);
    let root5 = merkle_root(&leaves);
    let height = 5u64;
    let store = Store {
        base: 3,
        tip: 10,
        map: BTreeMap::new(),
    }
    .hold(height, header_with(root5));
    let anchor = CheckpointAnchor {
        height: 100,
        root: h(99),
    };

    // The sub proves fine; the root's raw fetch is the last reply the
    // scripted server has (no history/merkle follow) → root unresolved.
    let replies = vec![
        raw_reply(1, &sub_raw),
        history_reply(2, &sub_id, height),
        merkle_reply(3, height, 1, &branch_sub),
        raw_reply(4, &sub_raw),
        raw_reply(5, &plain_raw()), // the "root": not a NewAsset → rung 2 aborts
    ];
    let (mut client, _rx) = client_with(replies).await;
    let (db, _dir) = fresh_db("am-rootmiss");

    let res = resolve(
        db.conn(),
        Some(&mut client),
        Some(&store),
        &anchor,
        None,
        None,
        &sub_id,
    )
    .await
    .expect("resolves");
    assert_eq!(
        res.meta.source,
        MetaSource::Verified,
        "the sub itself proved"
    );
    assert_eq!(
        res.meta.name, "subcoin",
        "unresolvable root → bare sub-name"
    );
}

// ---------------------------------------------------------------------------
// P4F-9: the explorer rung's body is capped (256 KiB)
// ---------------------------------------------------------------------------

/// An over-cap reply from the (user-configured) gateway is refused before
/// it is buffered: the declared Content-Length alone exceeds the 256 KiB
/// cap, so `fetch` fails as a cache-layer error (the ladder falls through)
/// instead of allocating arbitrarily (P4F-9).
#[tokio::test]
async fn explorer_reply_over_the_body_cap_is_refused() {
    // ~300 KiB reply: the declaration alone already exceeds the cap.
    let body = format!(
        "{{\"success\":\"true\",\"pad\":\"{}\"}}",
        "x".repeat(300 * 1024)
    );
    let addr = spawn_explorer(body).await;
    let svc = ServiceClient::new(None, Default::default()).expect("service client");
    let ex = Explorer::new(format!("http://{addr}"), &svc);
    let err = ex
        .fetch(&"ab".repeat(32))
        .await
        .expect_err("over-cap body refused");
    assert!(
        err.to_string().contains("too large"),
        "expected the body-cap refusal, got: {err}"
    );
}

// ---------------------------------------------------------------------------
// P5-FX-024b (Fable 024 item 2): the ONE user-requested resolve — with the
// Electrum fast path OFF it still asks the configured server (the explicit
// request is the consent); no server is the typed `NoElectrumServers`; a
// cached `Verified` row answers without a single socket.
// ---------------------------------------------------------------------------

/// The scripted Electrum on a DEDICATED thread with its own current-thread
/// runtime: the resolve under test builds a runtime of its own on the
/// calling thread and blocks it, so the server must not be a task of that
/// runtime (it would deadlock waiting for itself). The server thread's
/// runtime is kept driving (the sleep loop) so the accept-loop task
/// answers for the whole test; it leaks until process exit — fine in tests.
fn scripted_server_thread(replies: Vec<String>) -> SocketAddr {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("server runtime");
        rt.block_on(async move {
            let addr = spawn_scripted_many(replies).await;
            tx.send(addr).expect("addr out");
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    });
    rx.recv().expect("server bound")
}

/// One data dir shaped like a started Core's: the chain store (held
/// headers, for the merkle proof) at `<dir>/regtest`, one pre-built wallet
/// db holding one confirmed asset coin at `<dir>/regtest/wallets/w.sqlite`.
fn core_dir_with_asset_and_store(dir: &std::path::Path, f: &TailFixture) {
    let chain = dir.join("regtest");
    std::fs::create_dir_all(chain.join("wallets")).unwrap();
    let store = disk_store("fx024b-store", f.root, f.height, f.height);
    for entry in std::fs::read_dir(&store).unwrap() {
        let entry = entry.unwrap();
        std::fs::rename(entry.path(), chain.join(entry.file_name())).unwrap();
    }
    let (_ledger, wallet) = wallet_with_asset_coin("fx024b-wallet", &f.id_hex, f.height);
    std::mem::drop(_ledger); // flush the WAL before the move
    for name in ["wallet.sqlite", "wallet.sqlite-wal", "wallet.sqlite-shm"] {
        let src = wallet.parent().unwrap().join(name);
        if src.exists() {
            std::fs::rename(&src, chain.join("wallets").join("w.sqlite")).unwrap();
        }
    }
}

/// Electrum OFF (the default — the fast path never runs) and one server
/// configured: the user-requested resolve still asks that server, the
/// ladder proves the held asset, and the `Verified` row unblocks the send
/// gate. (The ladder reaching `Verified` is itself the contact proof: with
/// no explorer configured only the Electrum rung can produce it.)
#[tokio::test]
async fn resolve_asset_with_electrum_off_proves_from_the_configured_server() {
    let _g = lock().await;
    let f = tail_fixture("TESTCOIN", 8, false, "QmTestRef", true, None);
    let srv = scripted_server_thread(step_replies(&f));
    let dir = fresh_dir("fx024b-off");
    core_dir_with_asset_and_store(&dir, &f);

    let mut cfg = core_config(dir.clone());
    cfg.electrum_servers = vec![format!("127.0.0.1:{}", srv.port())];
    // `electrum_enabled` stays FALSE — the fast path is off (the default).
    let core = CoreOnly::new(Core::start(cfg).unwrap_or_else(|e| panic!("Core::start: {e}")));

    // The resolve drives its own current-thread runtime — run it off the
    // pool so the (separate-thread) scripted server keeps answering.
    // `Core::resolve_asset` is a one-line forward to this (pinned by the
    // no-server test below); the slot is process-wide, so the call needs
    // no move of `core`.
    let id = f.id_hex.clone();
    let id_call = id.clone();
    let meta = tokio::task::spawn_blocking(move || rl_core::spv::spv_resolve_asset(&id_call))
        .await
        .expect("resolve joins")
        .unwrap_or_else(|e| panic!("resolve: {e}"));
    assert_eq!(meta.source, MetaSource::Verified);
    assert_eq!(meta.name, "TESTCOIN");
    assert_eq!(
        meta.decimals,
        Some(8),
        "decimals verified → sends unblocked"
    );

    // The send gate's read now passes through the public API too.
    assert_eq!(
        core.asset_meta_source(&id).await,
        Some(MetaSource::Verified)
    );
    core.stop();
}

/// No server configured (any Electrum state): the typed error — the GUI's
/// sheet names this state and disables its Verify button. No wallet needed:
/// the check happens before anything else.
#[tokio::test]
async fn resolve_asset_without_a_configured_server_is_typed() {
    let _g = lock().await;
    let core = CoreOnly::new(
        Core::start(core_config(fresh_dir("fx024b-nosrv")))
            .unwrap_or_else(|e| panic!("Core::start: {e}")),
    );
    let err = core.resolve_asset(&"ab".repeat(32)).unwrap_err();
    assert_eq!(err, CoreError::NoElectrumServers, "typed, not a string");
    core.stop();
}

/// A cached `Verified` row answers with ZERO sockets (a repeat "Verify"
/// press must not re-contact a server): the counting listener sees nothing.
#[tokio::test]
async fn resolve_asset_cached_verified_never_opens_a_socket() {
    let _g = lock().await;
    let dir = fresh_dir("fx024b-cached");
    std::fs::create_dir_all(dir.join("regtest").join("wallets")).unwrap();

    // A plain listener counting incoming connections.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let listener_port = listener.local_addr().unwrap().port();
    let count = Arc::new(AtomicU32::new(0));
    let count_task = count.clone();
    tokio::spawn(async move {
        while listener.accept().await.is_ok() {
            count_task.fetch_add(1, Ordering::SeqCst);
        }
    });

    let mut cfg = core_config(dir.clone());
    cfg.electrum_servers = vec![format!("127.0.0.1:{listener_port}")];
    let core = CoreOnly::new(Core::start(cfg).unwrap_or_else(|e| panic!("Core::start: {e}")));
    core.create_wallet(CreateWallet {
        name: "w".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        passphrase: None,
    })
    .await
    .unwrap_or_else(|e| panic!("create_wallet: {e}"));

    let id = "ab".repeat(32);
    {
        let db = WalletDb::open(dir.join("regtest").join("wallets").join("w.sqlite"))
            .expect("wallet db");
        cache_upsert(
            db.conn(),
            &CachedMeta {
                asset_id: id.clone(),
                name: "TESTCOIN".into(),
                decimals: Some(8),
                unique: false,
                reference_hash: None,
                source: MetaSource::Verified,
            },
        )
        .expect("upsert");
    }

    let meta = core
        .resolve_asset(&id)
        .unwrap_or_else(|e| panic!("resolve: {e}"));
    assert_eq!(meta.source, MetaSource::Verified);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        count.load(Ordering::SeqCst),
        0,
        "no socket for a cached row"
    );
    core.stop();
}
