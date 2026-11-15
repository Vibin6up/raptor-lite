//! Quorum history tests (card P3-A1-3): `SmlSync::quorums_at` over covered
//! and uncovered heights.
//!
//! Covered heights are served from the stored snapshots without a fetch (the
//! nearest snapshot at or below the height, newest first); uncovered heights
//! fetch exactly one jump diff (`getmnlistd(nearest stored, block(height))`),
//! verified against the stored header, before answering. An in-process stub
//! fetcher counts the fetches and records their base hashes.
//
// Clippy's `allow-expect-in-tests` (clippy.toml) covers only code inside
// `#[test]` functions; the helpers below also panic on mismatch, so the
// file-level allow restores that policy for them.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use rl_p2p::mn::MnListDiff;
use rl_p2p::peer::transport::Endpoint;
use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{Decodable, Decoder};
use rl_primitives::hash::Hash256;
use rl_spv::sml::fetch::MnListFetcher;
use rl_spv::sml::store::{LATEST_SNAPSHOT_HEIGHT, SmlStore};
use rl_spv::sml::sync::{SliceHeaders, SmlSync};
use rl_spv::sml::{SmlError, cbtx_proof_root};
use rl_spv::store::migrations::migrate;
use rusqlite::{Connection, params};

const PORT: u16 = 9999;
const GOOD: &str = "good";

const REGTEST_FULL: &str = "regtest_full_base0_tip.json";
const REGTEST_INCR: &str = "regtest_incremental_59c1789ab790864e_881f3940d9262036.json";

// ---------------------------------------------------------------------------
// Vector loading (same shape as sml_sync.rs; vectors stay display-hex).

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
// Fixture: the regtest vector chain as two diffs plus synthetic headers.

/// Same synthetic-header trick as sml_sync.rs: a header's merkle root is the
/// diff's coinbase proof root; the diff's wire hashes are patched to the
/// synthetic header hashes so `apply_diff`'s header check passes. The PMT /
/// SML / quorum-root checks are untouched.
struct Fixture {
    full: MnListDiff,
    incr: MnListDiff,
    header1: BlockHeader,
    header2: BlockHeader,
}

fn regtest_fixture() -> Fixture {
    let full = decode_diff(&load(REGTEST_FULL));
    let incr = decode_diff(&load(REGTEST_INCR));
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

/// A synthetic header at an arbitrary height whose merkle root is the
/// (unchanged) coinbase proof root of `incr`.
fn synthetic_header(prev: Hash256, incr: &MnListDiff) -> BlockHeader {
    BlockHeader {
        version: 0x2000_0000,
        prev_block: prev,
        merkle_root: cbtx_proof_root(incr).expect("incremental coinbase PMT verifies"),
        time: 0,
        bits: 0,
        nonce: 0,
    }
}

// ---------------------------------------------------------------------------
// Stub fetcher: in-process, counts calls, emulates getmnlistd(base, block).

/// Serves a diff that reaches the requested block — the full vector for its
/// own terminal block (a zero-base full list), otherwise the incremental
/// vector's coinbase PMT rebased onto the request, exactly what the network
/// answers. Every attempt is logged as (endpoint, base).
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
        block: Hash256,
    ) -> Pin<Box<dyn Future<Output = Result<MnListDiff, SmlError>> + Send + 'a>>
    where
        Self: 'a,
    {
        let who = format!("{}:{}", endpoint.host, endpoint.port);
        let full = self.full.clone();
        let incr = self.incr.clone();
        let calls = self.calls.clone();
        Box::pin(async move {
            calls.lock().unwrap().push((who, base));
            // The full vector is only valid at its own terminal block; any
            // later block is reached incrementally — the incremental vector's
            // coinbase PMT proves it, rebased onto the request as the network
            // would.
            let diff = if base == Hash256::ZERO && full.block_hash == block {
                full
            } else {
                let mut diff = incr;
                diff.base_block_hash = base;
                diff.block_hash = block;
                diff
            };
            Ok(diff)
        })
    }
}

fn peers() -> Vec<Endpoint> {
    vec![Endpoint::new(GOOD.to_string(), PORT)]
}

/// A fresh in-memory database already migrated to the current schema —
/// what `Store::open` builds before any wallet use.
fn migrated_db() -> Connection {
    let conn = Connection::open(":memory:").unwrap();
    migrate(&conn).unwrap();
    conn
}

// ---------------------------------------------------------------------------
// Tests.

#[tokio::test]
async fn covered_height_needs_no_fetch_and_resolves_mined_heights() {
    let fx = regtest_fixture();
    let pairs = [(1u64, fx.header1), (2u64, fx.header2)];
    let headers = SliceHeaders::new(&pairs);
    let db = migrated_db();

    // Drive the chain per block (run): the 3 full-diff quorums are stamped
    // with the terminal height of the diff that first applied them (1 here).
    let sml = SmlSync::with_fetcher(StubFetcher::new(fx.full.clone(), fx.incr.clone()));
    let n = sml.run(&db, &headers, 10, &peers()).await.expect("run");
    assert_eq!(n, 2);

    // Covered: height 2 is the latest snapshot — zero fetches, quorums from
    // the stored state, mined heights resolved from the table.
    let stub = StubFetcher::new(fx.full.clone(), fx.incr.clone());
    let sml = SmlSync::with_fetcher(stub.clone());
    let qs = sml
        .quorums_at(&db, &headers, 100, 2, &peers())
        .await
        .expect("quorums_at(100, 2)");
    assert_eq!(stub.log().lock().unwrap().len(), 0, "covered: no fetch");
    assert_eq!(qs.len(), 2, "type 100 has 2 commitments in the vector");
    for q in &qs {
        assert_eq!(q.llmq_type, 100);
        assert_eq!(
            q.mined_height, 1,
            "first-appearance height of the full diff"
        );
    }
    // Newest-first order matches the stored state's order.
    let state = SmlStore::load_latest(&db)
        .expect("latest")
        .expect("snapshot");
    let stored: Vec<_> = state.quorums(100).iter().map(|q| q.quorum_hash).collect();
    let got: Vec<_> = qs.iter().map(|q| q.quorum_hash).collect();
    assert_eq!(got, stored);

    // Backward from a later snapshot: height 1 is not covered (latest is 2,
    // no periodic row in between) — one full-diff fetch against block 1.
    let stub = StubFetcher::new(fx.full.clone(), fx.incr.clone());
    let sml = SmlSync::with_fetcher(stub.clone());
    let qs1 = sml
        .quorums_at(&db, &headers, 100, 1, &peers())
        .await
        .expect("quorums_at(100, 1)");
    let log = stub.log();
    let log = log.lock().unwrap();
    assert_eq!(log.len(), 1, "backward: exactly one fetch");
    assert_eq!(log[0].1, Hash256::ZERO, "base is the zero hash (full list)");
    assert_eq!(qs1.len(), 2);
    assert!(qs1.iter().all(|q| q.mined_height == 1));
    // A backward resolution must not move the latest snapshot back.
    let latest = SmlStore::load_latest(&db)
        .expect("latest")
        .expect("snapshot");
    assert_eq!(latest.height(), 2);
}

#[tokio::test]
async fn uncovered_height_fetches_one_jump_diff_and_records_heights() {
    let fx = regtest_fixture();
    let pairs = [(1u64, fx.header1), (2u64, fx.header2)];
    let headers = SliceHeaders::new(&pairs);
    let db = migrated_db();

    // Fresh store: nothing covers height 1 → one full-list jump diff
    // (base zero). The regtest vectors only prove a full list at their
    // own first block, so a fresh-store jump is verifiable at height 1.
    let stub = StubFetcher::new(fx.full.clone(), fx.incr.clone());
    let sml = SmlSync::with_fetcher(stub.clone());
    let qs = sml
        .quorums_at(&db, &headers, 100, 1, &peers())
        .await
        .expect("quorums_at(100, 1)");
    let log = stub.log();
    let log = log.lock().unwrap();
    assert_eq!(log.len(), 1, "uncovered: exactly one fetch");
    assert_eq!(log[0].1, Hash256::ZERO, "base is the zero hash (full list)");
    assert_eq!(qs.len(), 2);
    // Jump resolution stamps every newly recorded quorum with the jump
    // terminal (an upper bound on the mined height; exact for run's
    // per-block application).
    for q in &qs {
        assert_eq!(q.mined_height, 1);
    }
    let (n_rows, n_h1, n_null): (i64, i64, i64) = db
        .query_row(
            "SELECT COUNT(*),
                    SUM(CASE WHEN height = 1 THEN 1 ELSE 0 END),
                    SUM(CASE WHEN height IS NULL THEN 1 ELSE 0 END)
             FROM quorums",
            params![],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        )
        .expect("quorum count query");
    assert_eq!(n_rows, 3, "the full diff carries 3 quorums");
    assert_eq!(n_h1, 3);
    assert_eq!(n_null, 0, "every recorded quorum carries a resolved height");
    // The resolved state was persisted as the latest snapshot.
    let latest = SmlStore::load_latest(&db)
        .expect("latest")
        .expect("snapshot");
    assert_eq!(latest.height(), 1);
}

#[tokio::test]
async fn backwards_resolution_uses_nearest_periodic_snapshot() {
    let fx = regtest_fixture();
    let db = migrated_db();
    let stub = StubFetcher::new(fx.full.clone(), fx.incr.clone());
    let sml = SmlSync::with_fetcher(stub.clone());
    // Forward-resolve 1: a fresh store only proves the full list at its
    // first block, so the initial jump lands there (base zero).
    let pairs = [(1u64, fx.header1), (2u64, fx.header2)];
    let headers = SliceHeaders::new(&pairs);
    let (state1, _) = sml
        .state_at(&db, &headers, 1, &peers())
        .await
        .expect("state_at(1)");
    assert_eq!(state1.height(), 1);

    // Simulate a wallet that has moved far ahead: keep a periodic row at
    // 1000 carrying the height-1 state blob, then forward-resolve 1200 —
    // the same full→incremental application run() performs per block.
    let blob: Vec<u8> = db
        .query_row(
            "SELECT state FROM sml_snapshots WHERE height = ?1",
            params![LATEST_SNAPSHOT_HEIGHT],
            |r| r.get(0),
        )
        .expect("state-1 blob");
    db.execute(
        "INSERT INTO sml_snapshots (height, merkle_root, received_at, state)
         VALUES (1000, ?1, 0, ?2)",
        params![fx.header1.hash().as_bytes(), blob],
    )
    .expect("periodic row");
    // The jump from height 1 to 1200 moves the sliding latest row past
    // the target.
    let header1200 = synthetic_header(fx.header2.hash(), &fx.incr);
    let pairs = [
        (1u64, fx.header1),
        (2u64, fx.header2),
        (1200u64, header1200),
    ];
    let headers = SliceHeaders::new(&pairs);
    let (state1200, verified) = sml
        .state_at(&db, &headers, 1200, &peers())
        .await
        .expect("state_at(1200)");
    assert!(verified, "forward jump fetches and verifies");
    assert_eq!(state1200.height(), 1200);

    // Height 1100: the latest (1200) is above it, so the base is the
    // newest periodic row at or below 1100 (1000) — whose state is the
    // chain state at height 1 (block hash: header1).
    let header1100 = synthetic_header(fx.header2.hash(), &fx.incr);
    let pairs = [
        (1u64, fx.header1),
        (2u64, fx.header2),
        (1100u64, header1100),
    ];
    let headers = SliceHeaders::new(&pairs);
    let qs = sml
        .quorums_at(&db, &headers, 100, 1100, &peers())
        .await
        .expect("quorums_at(100, 1100)");
    let log = stub.log();
    let log = log.lock().unwrap().clone();
    assert_eq!(log.len(), 3, "one fetch per resolved state");
    assert_eq!(
        log[2].1,
        fx.header1.hash(),
        "base is the periodic snapshot's state block hash (header1), not zero and not the latest's"
    );
    assert_eq!(
        qs.len(),
        2,
        "quorums active at 1100 come from the base state"
    );

    // Backward resolutions never move the latest snapshot.
    let latest = SmlStore::load_latest(&db)
        .expect("latest")
        .expect("snapshot");
    assert_eq!(
        latest.height(),
        1200,
        "latest row still holds the forward snapshot"
    );
}

#[tokio::test]
async fn missing_header_is_a_typed_error() {
    let fx = regtest_fixture();
    let pairs = [(1u64, fx.header1), (2u64, fx.header2)];
    let headers = SliceHeaders::new(&pairs);
    let db = migrated_db();

    let stub = StubFetcher::new(fx.full.clone(), fx.incr.clone());
    let sml = SmlSync::with_fetcher(stub.clone());
    let err = sml
        .quorums_at(&db, &headers, 100, 5, &peers())
        .await
        .expect_err("no stored header at 5");
    match err {
        SmlError::MissingHeader(h) => assert_eq!(h, 5),
        other => panic!("expected MissingHeader(5), got {other}"),
    }
    assert_eq!(
        stub.log().lock().unwrap().len(),
        0,
        "no fetch before the header check"
    );
}
