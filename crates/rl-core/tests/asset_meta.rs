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
//! - the cache (migration 4) survives a restart, and a cached row
//!   short-circuits the ladder without a request;
//! - writes are rank-monotone (`verified` > `unverified` > `raw`);
//! - `Core::asset_meta_source` reads the cache for P4-B3-2's refusal.
#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::Duration;

use rl_core::api::{Core, CoreConfig, CreateWallet, SecretString};
use rl_core::asset_meta::{CachedMeta, Explorer, cache_get, cache_upsert, resolve};
use rl_core::{Chain, MetaSource};
use rl_electrum::{
    CheckpointAnchor, ElectrumClient, Endpoint, HeldHeaders, raw_tx_id, verify_raw_tx_id,
};
use rl_primitives::block::BlockHeader;
use rl_primitives::hash::Hash256;
use rl_primitives::merkle::merkle_root;
use rl_primitives::tx::AssetMeta;
use rl_services::ServiceClient;
use rl_store::WalletDb;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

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

/// Rung 2 is skipped without the creating tx's block height (the filtered
/// ElectrumX protocol has no tx→height lookup, so the caller supplies it).
/// Even with valid proven replies available, `height = None` means NO
/// electrum request is sent and the ladder falls through to the configured
/// explorer (`unverified`).
#[tokio::test]
async fn rung2_skipped_when_height_is_none() {
    let f = fixture("TESTCOIN", 4, true, "QmTestRef");
    // Valid proven replies WOULD yield `verified` if rung 2 ran.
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
        None, // no height → rung 2 must be skipped
        &f.id_hex,
    )
    .await
    .expect("resolves");

    // No electrum request was sent at all — rung 2 bailed before any call.
    assert!(
        rx.try_recv().is_err(),
        "rung 2 must not reach Electrum without a height"
    );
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
        assert_eq!(db.current_version().unwrap(), 4, "migration 4 applied");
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
    assert_eq!(db.current_version().unwrap(), 4);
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
    let core =
        Core::start(core_config(fresh_dir("am-nw"))).unwrap_or_else(|e| panic!("Core::start: {e}"));
    assert_eq!(core.asset_meta_source(&"ab".repeat(32)).await, None);
    core.shutdown().await;
}

/// With a wallet: a cached `verified` row is reported for its id, an
/// unresolved id stays `None`, and `assets()` keeps working (no held
/// coins → no balances).
#[tokio::test]
async fn asset_meta_source_reads_the_cache() {
    let _g = lock().await;
    let dir = fresh_dir("am-wallet");
    let core = Core::start(core_config(dir.clone())).unwrap_or_else(|e| panic!("Core::start: {e}"));
    core.create_wallet(CreateWallet {
        name: "w".into(),
        password: SecretString::new("pw".to_string()),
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
    core.shutdown().await;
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
