//! SML fetcher, sync and persistence tests (card P3-A1-2).
//!
//! The TCP fetcher is exercised against a real localhost peer (handshake +
//! frame round-trip, read timeout on a silent peer). The sync driver runs
//! over the regtest vector chain with a stub fetcher (peer rotation,
//! snapshot persistence, restart resume). The store layer is exercised for
//! snapshot cadence and the v1 → v2 migration, the latter through the public
//! API only.
//
// Clippy's `allow-expect-in-tests` (clippy.toml) covers only code inside
// `#[test]` functions; the helpers below also panic on mismatch, so the
// file-level allow restores that policy for them.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rl_p2p::cmd::{Command, names};
use rl_p2p::framing::Frame;
use rl_p2p::mn::MnListDiff;
use rl_p2p::payload::Payload;
use rl_p2p::peer::handshake::{Handshake, HandshakeConfig};
use rl_p2p::peer::transport::{Endpoint, Transport};
use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{Decodable, Decoder};
use rl_primitives::hash::Hash256;
use rl_spv::sml::fetch::TcpMnListFetcher;
use rl_spv::sml::store::{LATEST_SNAPSHOT_HEIGHT, SNAPSHOT_PERIOD, SmlStore};
use rl_spv::sml::sync::{SliceHeaders, SmlSync};
use rl_spv::sml::{MnListFetcher, SmlError, SmlState, cbtx_proof_root};
use rl_spv::store::migrations::{MIGRATIONS, migrate};
use rusqlite::{Connection, params};

/// Test magic — the handshake only needs both sides to agree.
const MAGIC: [u8; 4] = [0x70, 0x8d, 0x8e, 0x8f];
const DEAD: &str = "dead";
const GOOD: &str = "good";
const PORT: u16 = 9999;

const REGTEST_FULL: &str = "regtest_full_base0_tip.json";
const REGTEST_INCR: &str = "regtest_incremental_59c1789ab790864e_881f3940d9262036.json";

// ---------------------------------------------------------------------------
// Vector loading (same shape as sml_vectors.rs; vectors stay display-hex).

fn vector_dir() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.join("../../test-vectors/mnlistdiff")
}

fn load(name: &str) -> serde_json::Value {
    let path = vector_dir().join(name);
    let raw =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

fn hex_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

fn decode_diff(v: &serde_json::Value) -> MnListDiff {
    let payload = hex_bytes(v["raw_payload_hex"].as_str().unwrap());
    let mut d = Decoder::new(payload.as_slice());
    MnListDiff::decode(&mut d).unwrap()
}

// ---------------------------------------------------------------------------
// Fixture: the regtest vector chain as two diffs plus two synthetic headers.

/// The vectors carry no full block header (see the sml_vectors.rs docs): a
/// synthetic header's merkle root is the diff's coinbase proof root, and the
/// diff's wire hashes are patched to the synthetic header hashes so
/// `apply_diff`'s header check passes. The PMT / SML / quorum-root checks are
/// untouched — they compare commitments against the header's merkle root.
struct Fixture {
    full: MnListDiff,
    incr: MnListDiff,
    header1: BlockHeader,
    header2: BlockHeader,
}

fn regtest_fixture() -> Fixture {
    let full_v = load(REGTEST_FULL);
    let incr_v = load(REGTEST_INCR);
    let full = decode_diff(&full_v);
    let incr = decode_diff(&incr_v);
    assert_eq!(
        full.base_block_hash,
        Hash256::ZERO,
        "the full vector is base zero"
    );

    let header1 = BlockHeader {
        version: 0x2000_0000,
        prev_block: Hash256::ZERO,
        merkle_root: cbtx_proof_root(&full).expect("full coinbase PMT verifies"),
        time: 0,
        bits: 0,
        nonce: 0,
    };
    let header2 = BlockHeader {
        version: 0x2000_0000,
        prev_block: header1.hash(),
        merkle_root: cbtx_proof_root(&incr).expect("incremental coinbase PMT verifies"),
        time: 0,
        bits: 0,
        nonce: 0,
    };

    let mut full = full;
    full.block_hash = header1.hash();
    // full.base_block_hash stays zero: a full list applies to fresh state.
    let mut incr = incr;
    incr.base_block_hash = header1.hash();
    incr.block_hash = header2.hash();

    Fixture {
        full,
        incr,
        header1,
        header2,
    }
}

// ---------------------------------------------------------------------------
// Stub fetcher: peer rotation without a network.

/// In-process fetcher: `dead` always fails (the peer-switch target), `good`
/// serves the fixture diffs keyed by base hash (zero → full list, otherwise
/// the incremental). Every attempt is logged as (endpoint, base).
#[derive(Clone)]
struct StubFetcher {
    full: MnListDiff,
    incr: MnListDiff,
    calls: Arc<Mutex<Vec<(String, Hash256)>>>,
}

impl StubFetcher {
    fn new(full: MnListDiff, incr: MnListDiff) -> Self {
        Self {
            full,
            incr,
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn log(&self) -> Arc<Mutex<Vec<(String, Hash256)>>> {
        self.calls.clone()
    }
}

impl MnListFetcher for StubFetcher {
    fn fetch_diff<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        base: Hash256,
        _block: Hash256,
    ) -> Pin<Box<dyn Future<Output = Result<MnListDiff, SmlError>> + Send + 'a>>
    where
        Self: 'a,
    {
        let who = format!("{}:{}", endpoint.host, endpoint.port);
        let dead = endpoint.host == DEAD;
        let calls = self.calls.clone();
        let full = self.full.clone();
        let incr = self.incr.clone();
        Box::pin(async move {
            calls.lock().unwrap().push((who.clone(), base));
            if dead {
                return Err(SmlError::Connect {
                    endpoint: who,
                    reason: "no route to host".into(),
                });
            }
            Ok(if base == Hash256::ZERO { full } else { incr })
        })
    }
}

// ---------------------------------------------------------------------------
// Shared helpers.

/// A fresh in-memory database already migrated to the current schema — what
/// `Store::open` builds before any wallet use.
fn migrated_db() -> Connection {
    let conn = Connection::open(":memory:").unwrap();
    migrate(&conn).unwrap();
    conn
}

/// Accept one connection on a fresh localhost port, complete the handshake,
/// then hand the live transport to `after`. Returns the bound address.
async fn in_memory_peer<F, Fut>(after: F) -> SocketAddr
where
    F: FnOnce(Transport) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut hs = Handshake::new(Transport::Direct(stream), HandshakeConfig::new(MAGIC));
        hs.start(Duration::from_secs(10)).await.unwrap();
        after(hs.into_inner()).await;
    });
    addr
}

// ---------------------------------------------------------------------------
// Fetcher tests (real localhost TCP peers).

/// Happy path: the fetcher opens a real TCP peer, completes the handshake,
/// sends `getmnlistd`, and decodes the peer's `mnlistdiff` frame back into
/// the exact vector diff that was served.
#[tokio::test]
async fn fetcher_round_trips_mnlistdiff_against_a_live_peer() {
    let v = load(REGTEST_FULL);
    let expected = decode_diff(&v);
    let payload = hex_bytes(v["raw_payload_hex"].as_str().unwrap());
    let want_block = expected.block_hash;

    let addr = in_memory_peer(move |t| async move {
        let mut t = t;
        // The handshake's verack is fire-and-forget on both sides (spec 10
        // §3.10), so the client's verack lands in this buffer BEFORE the
        // getmnlistd. A real Core peer's receive path processes it; a
        // scripted peer must drain it explicitly.
        loop {
            let raw = t.read_frame().await.unwrap();
            let f = Frame::decode(&raw).unwrap();
            match f.command.as_str() {
                names::GETMNLISTD => {
                    match Payload::decode(&f.command, &f.payload).unwrap() {
                        Payload::GetMnListD(g) => {
                            assert_eq!(g.base_block_hash, Hash256::ZERO, "base hash");
                            assert_eq!(g.block_hash, want_block, "block hash");
                        }
                        other => panic!("unexpected getmnlistd payload: {other:?}"),
                    }
                    break;
                }
                names::VERACK => {} // handshake residue — drain
                other => panic!("unexpected frame before the getmnlistd: {other}"),
            }
        }
        let frame = Frame::new(MAGIC, Command::new(names::MNLISTDIFF).unwrap(), payload).unwrap();
        t.write_frame(&frame).await.unwrap();
        // Keep reading until the client closes: dropping a socket with
        // unread client data answers with RST, and an RST landing before
        // the client reads the reply fails the fetch ("Connection reset by
        // peer" — gate 7). Core never hangs up after one reply; it keeps
        // the connection open, so draining is the faithful behaviour.
        while t.read_frame().await.is_ok() {}
    })
    .await;

    let ep = Endpoint::new("127.0.0.1", addr.port());
    let fetcher = TcpMnListFetcher::new(MAGIC);
    let diff = fetcher
        .fetch_diff(&ep, Hash256::ZERO, expected.block_hash)
        .await
        .expect("fetch succeeds against the live peer");
    assert_eq!(
        diff, expected,
        "round-tripped mnlistdiff decodes byte-identical"
    );
    assert!(fetcher.bytes_fetched() > 0, "wire bytes are counted");
}

/// A peer that completes the handshake and then goes silent: the read
/// timeout fires and the attempt fails with `SmlError::Wire` — the reason
/// the sync loop rotates to the next peer instead of hanging.
#[tokio::test]
async fn fetcher_times_out_on_a_silent_peer() {
    let addr = in_memory_peer(|t| async move {
        let _hold = t; // keep the socket open, but never reply
        tokio::time::sleep(Duration::from_secs(5)).await;
    })
    .await;

    let ep = Endpoint::new("127.0.0.1", addr.port());
    let fetcher = TcpMnListFetcher::new(MAGIC).with_read_timeout(Duration::from_millis(300));
    let err = fetcher
        .fetch_diff(&ep, Hash256::ZERO, Hash256::ZERO)
        .await
        .expect_err("the silent peer must not answer");
    match err {
        SmlError::Wire { reason, .. } => {
            assert!(reason.contains("read timeout"), "reason: {reason}");
        }
        other => panic!("expected a Wire read timeout, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Sync driver tests (stub fetcher over the regtest vector chain).

/// The sync driver walks the regtest vector chain: a full list onto fresh
/// state (base zero), then the incremental on top. Each diff is tried on the
/// dead peer first and then fetched from the good one (rotation), verified
/// against the synthetic headers, persisted, and its quorums recorded with a
/// NULL mined height (A1-3 resolves that later).
#[tokio::test]
async fn driver_applies_the_regtest_chain_and_rotates_peers() {
    let fx = regtest_fixture();
    let fetcher = StubFetcher::new(fx.full.clone(), fx.incr.clone());
    let log = fetcher.log();
    let sync = SmlSync::with_fetcher(fetcher);
    let h1 = fx.header1;
    let h2 = fx.header2;
    let pairs = [(1u64, h1), (2u64, h2)];
    let headers = SliceHeaders::new(&pairs);
    let peers = vec![Endpoint::new(DEAD, PORT), Endpoint::new(GOOD, PORT)];

    let db = migrated_db();
    let applied = sync
        .run(&db, &headers, 10, &peers)
        .await
        .expect("run succeeds");
    assert_eq!(applied, 2, "tip 10 - finality 8 = 2 blocks");

    // Peer rotation: every diff tries the dead peer first, then the good one.
    let calls = log.lock().unwrap();
    let who = calls.iter().map(|(w, _)| w.as_str()).collect::<Vec<_>>();
    assert_eq!(who, ["dead:9999", "good:9999", "dead:9999", "good:9999"]);
    assert_eq!(
        calls[0].1,
        Hash256::ZERO,
        "first fetch is a full list (base zero)"
    );
    assert_eq!(calls[3].1, h1.hash(), "second fetch is the incremental");
    drop(calls);

    // The latest snapshot carries the final state at the target height.
    let state = SmlStore::load_latest(&db)
        .unwrap()
        .expect("a latest snapshot row");
    assert_eq!(state.height(), 2);
    assert_eq!(state.block_hash(), h2.hash());
    assert_eq!(
        state.entries().len(),
        8,
        "7 full-list entries + 1 incremental entry"
    );
    assert_eq!(state.quorums(100).len(), 2);
    assert_eq!(state.quorums(101).len(), 1);

    // Quorums are recorded keyed by llmqType, stamped with the terminal
    // height of the diff that first applied them (P3-A1-3: `run` stamps
    // per-block heights, so the full diff's 3 quorums land at height 1).
    let (n, n_h1, n100, n101): (i64, i64, i64, i64) = db
        .query_row(
            "SELECT COUNT(*), SUM(height = 1), SUM(llmq_type = 100), SUM(llmq_type = 101)
             FROM quorums",
            [],
            |r| -> rusqlite::Result<_> { Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)) },
        )
        .unwrap();
    assert_eq!(
        n, 3,
        "the full vector adds 3 quorums, the incremental adds 0"
    );
    assert_eq!(
        n_h1, 3,
        "each stamped with the full diff's terminal height (1)"
    );
    assert_eq!(
        (n100, n101),
        (2, 1),
        "llmqType carried through from the commitments"
    );
}

/// Restart: with the store already at the target height, a second run loads
/// the latest snapshot, sees it is up to date, and performs zero fetches.
#[tokio::test]
async fn restart_resumes_from_the_latest_snapshot() {
    let fx = regtest_fixture();
    let fetcher = StubFetcher::new(fx.full.clone(), fx.incr.clone());
    let log = fetcher.log();
    let sync = SmlSync::with_fetcher(fetcher);
    let h1 = fx.header1;
    let h2 = fx.header2;
    let pairs = [(1u64, h1), (2u64, h2)];
    let headers = SliceHeaders::new(&pairs);
    let peers = vec![Endpoint::new(GOOD, PORT)];

    let db = migrated_db();
    let applied = sync
        .run(&db, &headers, 10, &peers)
        .await
        .expect("first run");
    assert_eq!(applied, 2);
    let fetched = log.lock().unwrap().len();
    assert_eq!(fetched, 2, "first run fetches exactly the two vector diffs");

    // Restart: same store, same tip. The latest snapshot is already at the
    // target — nothing is fetched, nothing re-applied.
    let applied = sync
        .run(&db, &headers, 10, &peers)
        .await
        .expect("restart run");
    assert_eq!(applied, 0, "restart is already up to date");
    assert_eq!(
        log.lock().unwrap().len(),
        fetched,
        "restart performs zero fetches"
    );

    let state = SmlStore::load_latest(&db)
        .unwrap()
        .expect("snapshot survived");
    assert_eq!(state.height(), 2);
    assert_eq!(state.block_hash(), h2.hash());
}

// ---------------------------------------------------------------------------
// Store layer tests.

/// Snapshot cadence: the latest snapshot row is always kept (height −1) and
/// periodic rows land exactly on the 1,000-block boundaries.
#[test]
fn snapshot_cadence_latest_row_plus_periodic_rows() {
    let db = migrated_db();

    // Hand-built state blob: u32 version | u32 height | 32-byte hash |
    // varint entry count (0) | varint quorum-type count (0).
    fn blob_at(height: u32, hash_byte: u8) -> Vec<u8> {
        let mut b = Vec::with_capacity(8 + 32 + 2);
        // Must equal sml::store::STATE_VERSION (bumped 0 -> 1 by P6-F007).
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&height.to_le_bytes());
        b.extend_from_slice(&[hash_byte; 32]);
        b.push(0); // varint: 0 entries
        b.push(0); // varint: 0 quorum types
        b
    }

    let at_999 = SmlState::deserialize(&blob_at(999, 0x11)).expect("valid blob");
    assert_eq!(at_999.height(), 999);
    SmlStore::save(&db, &at_999).unwrap();
    assert_eq!(
        row_heights(&db),
        vec![LATEST_SNAPSHOT_HEIGHT],
        "999 is not a period boundary"
    );

    let at_1000 = SmlState::deserialize(&blob_at(SNAPSHOT_PERIOD, 0x22)).expect("valid blob");
    SmlStore::save(&db, &at_1000).unwrap();
    assert_eq!(
        row_heights(&db),
        vec![LATEST_SNAPSHOT_HEIGHT, SNAPSHOT_PERIOD as i64],
        "1,000 lands a periodic row alongside the latest row"
    );

    assert!(
        SmlStore::load_at(&db, 999).unwrap().is_none(),
        "999 was never a periodic row"
    );
    let back = SmlStore::load_at(&db, SNAPSHOT_PERIOD as i64)
        .unwrap()
        .expect("periodic row reads back");
    assert_eq!(back.height(), SNAPSHOT_PERIOD);
    // 0x22 × 32 is palindromic, so display hex is stable under byte reversal.
    assert_eq!(back.block_hash().to_display_hex(), "22".repeat(32));
    let latest = SmlStore::load_latest(&db).unwrap().expect("latest row");
    assert_eq!(
        latest.height(),
        SNAPSHOT_PERIOD,
        "the latest row tracks the newest save"
    );
}

fn row_heights(db: &Connection) -> Vec<i64> {
    let mut stmt = db
        .prepare("SELECT height FROM sml_snapshots ORDER BY height")
        .unwrap();
    stmt.query_map([], |r| r.get(0))
        .unwrap()
        .map(|h| h.unwrap())
        .collect()
}

/// Migration v1 → v2 through the public API only: a store created by the v1
/// schema (version row at 1) is migrated in place — `quorums` gains
/// llmqType / commitment / public-key columns with the legacy rows mapped,
/// and `sml_snapshots` gains the serialized state blob.
#[test]
fn v1_store_migrates_to_v2() {
    let db = Connection::open(":memory:").unwrap();
    db.execute(
        "CREATE TABLE schema_version (version INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL)",
        [],
    )
    .unwrap();
    for stmt in MIGRATIONS[0].sql {
        db.execute(stmt, []).unwrap();
    }
    db.execute(
        "INSERT INTO schema_version (version, applied_at) VALUES (1, 0)",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO quorums (quorum_hash, height, members, sig, received_at)
         VALUES (?1, 5, ?2, ?3, 7)",
        params![vec![9u8; 32], vec![1u8; 4], vec![2u8; 6]],
    )
    .unwrap();

    let applied = migrate(&db).unwrap();
    assert_eq!(applied, 1, "only the v2 migration applies");

    let version: i64 = db
        .query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 2);

    for col in ["llmq_type", "commitment", "public_key"] {
        let has: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('quorums') WHERE name = ?1",
                params![col],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has, 1, "quorums.{col} missing after migration");
    }
    let has_state: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('sml_snapshots') WHERE name = 'state'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(has_state, 1, "sml_snapshots.state missing after migration");

    let (llmq, height, commitment, pubkey): (i64, i64, Vec<u8>, Vec<u8>) = db
        .query_row(
            "SELECT llmq_type, height, commitment, public_key FROM quorums WHERE quorum_hash = ?1",
            params![vec![9u8; 32]],
            |r| -> rusqlite::Result<_> { Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)) },
        )
        .unwrap();
    assert_eq!((llmq, height), (0, 5), "legacy rows map to llmqType 0");
    assert_eq!(commitment, vec![1u8; 4], "commitment ← members");
    assert_eq!(pubkey, vec![2u8; 6], "public_key ← sig");
}
