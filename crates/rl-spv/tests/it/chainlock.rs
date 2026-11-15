//! P3-A2-1 — ChainLock acceptance vector tests (spec 09 §3.9).
//!
//! All tests are fakes/stubs — no node, no network:
//! - The mainnet CLSIG vector `test-vectors/clsig/chainlocks.json` decodes and
//!   round-trips byte-for-byte.
//! - `regtest_full_base0_tip.json` provides a self-consistent mnlistdiff: its
//!   type-100 quorums are replaced with synthetic commitments whose
//!   `quorum_public_key` is a `dash-pkc` BLS key we hold, so a real BLS
//!   signature over the §3.9 sign hash verifies. `coinbaseV2` is re-encoded
//!   after patching `merkleRootQuorums`, and the coinbase PMT is rebuilt as a
//!   one-leaf proof for the new txid (`cbtx_proof_root` must prove exactly
//!   one tx).
//! - `SliceHeaders` + `Store::open_cold` + `HeaderChain` + a stub fetcher
//!   stand in for the node.
#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use dash_pkc::bls::{BlsScChia, BlsSecretKey};
use rl_p2p::PartialMerkleTree as WirePmt;
use rl_p2p::finality::Clsig;
use rl_p2p::mn::MnListDiff;
use rl_p2p::peer::transport::Endpoint;
use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};
use rl_primitives::hash::Hash256;
use rl_primitives::special::{QuorumCommitment, quorum_merkle_root};
use rl_primitives::tx::CoinbaseV2;
use rusqlite::Connection;
use serde_json::Value;

use rl_spv::chain::header_chain::HeaderChain;
use rl_spv::chainlock::{ChainLockError, ChainLockGuard, LiveStatus};
use rl_spv::params::{MAINNET, REGTEST};
use rl_spv::sml::fetch::MnListFetcher;
use rl_spv::sml::{SliceHeaders, SmlError, SmlSync};
use rl_spv::store::Store;

type Guard = ChainLockGuard<StubFetcher>;

/// Decode a hex string to bytes.
fn hex_bytes(hex: &str) -> Vec<u8> {
    let h = hex.trim_start_matches("0x");
    let mut out = Vec::with_capacity(h.len() / 2);
    for chunk in h.as_bytes().chunks(2) {
        out.push(u8::from_str_radix(std::str::from_utf8(chunk).unwrap(), 16).unwrap());
    }
    out
}

/// Unique scratch dir (no `tempfile` dep): cleaned on drop.
struct Tmp {
    path: PathBuf,
}

static TMP_SEQ: AtomicUsize = AtomicUsize::new(0);

impl Tmp {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "p3-a2-cl-{name}-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// One fake peer. `state_at` needs a non-empty peer list; the stub fetcher
/// ignores the endpoint.
fn peers() -> Vec<Endpoint> {
    vec![Endpoint::new("127.0.0.1", 10226)]
}

/// One keypair: `pk` goes into the fixture quorums, `sk` signs the clsig.
fn test_keypair() -> (BlsSecretKey<BlsScChia>, [u8; 48]) {
    let sk = BlsSecretKey::<BlsScChia>::from_bytes(&[42u8; 32]).unwrap();
    let pk = sk.public_key().to_bytes();
    (sk, pk)
}

/// Stub fetcher serving a fixed set of diffs keyed by base block hash
/// (`Hash256::ZERO` → the full-base diff, otherwise → the null incremental
/// diff), counting calls.
#[derive(Clone)]
struct StubFetcher {
    diffs: Arc<Vec<(Hash256, Arc<MnListDiff>)>>,
    calls: Arc<AtomicUsize>,
}

impl StubFetcher {
    fn new(diffs: Vec<(Hash256, MnListDiff)>) -> Self {
        let diffs = diffs.into_iter().map(|(b, d)| (b, Arc::new(d))).collect();
        Self {
            diffs: Arc::new(diffs),
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }
}

impl MnListFetcher for StubFetcher {
    fn fetch_diff<'a>(
        &'a self,
        _endpoint: &'a Endpoint,
        base: Hash256,
        _block: Hash256,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<MnListDiff, SmlError>> + Send + 'a>>
    where
        Self: 'a,
    {
        let found = self
            .diffs
            .iter()
            .find(|(b, _)| *b == base)
            .map(|(_, d)| (**d).clone());
        self.calls.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move { found.ok_or(SmlError::NoPeers) })
    }
}

fn load_full() -> MnListDiff {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../test-vectors/mnlistdiff/regtest_full_base0_tip.json"
    );
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let bytes = hex_bytes(v["raw_payload_hex"].as_str().unwrap());
    let mut dec = Decoder::new(&bytes);
    MnListDiff::decode(&mut dec).unwrap()
}

/// Replace `d`'s quorums with `hashes` many type-100 commitments carrying
/// `pk`, re-encode `coinbaseV2` with the patched `merkleRootQuorums`, and
/// rebuild the coinbase PMT as a one-leaf proof for the new txid
/// (`cbtx_proof_root` must prove exactly one tx).
///
/// The quorum root is computed the same way `apply_diff` does (re-encode
/// each `FinalCommitment` → `QuorumCommitment{raw}` → sort the leaves), so
/// step 3 verifies against the new set.
fn synthetic_quorums(d: &mut MnListDiff, pk: [u8; 48], hashes: &[Hash256]) {
    let template = d.new_quorums[0].clone();
    d.new_quorums = hashes
        .iter()
        .map(|h| {
            let mut c = template.clone();
            c.llmq_type = 100;
            c.quorum_hash = *h;
            c.quorum_public_key = pk;
            c
        })
        .collect();
    let commitments: Vec<QuorumCommitment> = d
        .new_quorums
        .iter()
        .map(|c| {
            let mut e = Encoder::new();
            c.encode(&mut e).unwrap();
            QuorumCommitment { raw: e.finish() }
        })
        .collect();
    let qroot = quorum_merkle_root(&commitments);
    let mut dec = Decoder::new(&d.cb_tx.extra);
    let mut cb = CoinbaseV2::decode(&mut dec).unwrap();
    cb.merkle_root_quorums = qroot;
    let mut e = Encoder::new();
    cb.encode(&mut e).unwrap();
    d.cb_tx.extra = e.finish();
    // Re-encode coinbaseV2 into the tx: the coinbase txid changes, so the
    // PMT leaf follows it.
    let mut e = Encoder::new();
    d.cb_tx.encode(&mut e).unwrap();
    let cb_txid = Hash256::of(&e.finish());
    d.mtree = WirePmt {
        total_transactions: 1,
        hashes: vec![cb_txid],
        node_flags: vec![0x01],
    };
}

/// Self-consistent header + diff pair from the regtest full vector.
fn fixture_header(d: &MnListDiff) -> (BlockHeader, MnListDiff) {
    use rl_spv::sml::cbtx_proof_root;
    let merkle = cbtx_proof_root(d).unwrap();
    let h = BlockHeader {
        version: 2,
        prev_block: d.base_block_hash,
        merkle_root: merkle,
        time: 1,
        bits: 0x207fffff,
        nonce: 0,
    };
    let mut d = d.clone();
    d.block_hash = h.hash();
    (h, d)
}

/// Arbitrary header (no vector relationship) for reject paths.
fn arbitrary_header(seed: u8) -> BlockHeader {
    BlockHeader {
        version: 2,
        prev_block: Hash256::ZERO,
        merkle_root: Hash256::of(&[seed]),
        time: seed as u32,
        bits: 0x207fffff,
        nonce: seed as u32,
    }
}

/// Open a cold store, build a stub SML sync and a guard over a chain whose
/// tip is `clsig_header`.
fn make_guard(
    name: &str,
    diffs: Vec<(Hash256, MnListDiff)>,
    clsig_header: &BlockHeader,
) -> (Guard, StubFetcher, Tmp) {
    let dir = Tmp::new(name);
    let store = Store::open_cold(dir.path(), 0).unwrap();
    let fetcher = StubFetcher::new(diffs);
    let mut chain = HeaderChain::new();
    chain.connect(clsig_header).unwrap();
    let guard = ChainLockGuard::with_sync(
        &REGTEST,
        store,
        chain,
        SmlSync::with_fetcher(fetcher.clone()),
    )
    .unwrap();
    (guard, fetcher, dir)
}

/// The quorums the fixture carries, as the §3.9 pool sees them (type 100,
/// mined at 1 — within every pool window these tests use).
fn fixture_quorums(fixture: &MnListDiff) -> Vec<rl_bls::Quorum> {
    fixture
        .new_quorums
        .iter()
        .filter(|c| c.llmq_type == 100)
        .map(|c| rl_bls::Quorum {
            llmq_type: 100,
            quorum_hash: *c.quorum_hash.as_bytes(),
            activation_height: 1,
            mined_height: 1,
            public_key: c.quorum_public_key,
        })
        .collect()
}

/// Sign the §3.9 sign hash for `height` with the test key (the guard selects
/// the same quorum deterministically — `select_signing_quorum` scores
/// `hash(type, quorumHash, requestId)`).
fn sign_clsig(
    sk: &BlsSecretKey<BlsScChia>,
    height: u32,
    block_hash: &Hash256,
    sel: &rl_bls::Quorum,
) -> [u8; 96] {
    let req = rl_bls::chainlock_request_id(height);
    let msg = rl_bls::build_sign_hash(100, &sel.quorum_hash, &req, block_hash.as_bytes());
    sk.sign_digest(&msg).to_bytes()
}

/// What the pool picks for `height` (mirrors the guard's own selection).
fn selected(fixture: &MnListDiff, height: u32) -> rl_bls::Quorum {
    let qs = fixture_quorums(fixture);
    let req = rl_bls::chainlock_request_id(height);
    let sel = rl_bls::select_signing_quorum(100, height, &req, &qs, 2).unwrap();
    *sel
}

fn clsig(height: i32, block_hash: Hash256, sig: [u8; 96]) -> Clsig {
    Clsig {
        height,
        block_hash,
        signature: sig,
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[test]
fn mainnet_vector_decodes_roundtrip() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../test-vectors/clsig/chainlocks.json"
    );
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let entry = &v["chainlocks"][0];
    let raw = hex_bytes(entry["payload_hex"].as_str().unwrap());
    let mut dec = Decoder::new(&raw);
    let clsig: Clsig = Clsig::decode(&mut dec).unwrap();
    assert_eq!(clsig.height, 1122354);
    assert_eq!(
        clsig.block_hash.to_display_hex(),
        "34f06550d4d7260e07cadd1d5472f08819d347a34d3a91dac7a13f82da96268f"
    );
    // The vector's own metadata agrees with the decoded fields.
    assert_eq!(entry["height"].as_i64().unwrap(), clsig.height as i64);
    assert_eq!(
        entry["block_hash"].as_str().unwrap(),
        clsig.block_hash.to_display_hex()
    );
    // Round-trip is byte-for-byte.
    let mut enc = Encoder::new();
    clsig.encode(&mut enc).unwrap();
    assert_eq!(enc.finish(), raw);
}

#[test]
fn params_expose_chainlock_llmq() {
    assert_eq!(
        MAINNET.chainlock_llmq(),
        rl_spv::params::ChainlockLlmq {
            llmq_type: 2,
            signing_pool: 4
        }
    );
    assert_eq!(
        REGTEST.chainlock_llmq(),
        rl_spv::params::ChainlockLlmq {
            llmq_type: 100,
            signing_pool: 2
        }
    );
}

#[tokio::test]
async fn accept_pins_stores_emits_event() {
    let (sk, pk) = test_keypair();
    let q1 = Hash256::of(b"p3-a2-synthetic-q1");
    let q2 = Hash256::of(b"p3-a2-synthetic-q2");
    let mut fixture = load_full();
    synthetic_quorums(&mut fixture, pk, &[q1, q2]);
    let (h1, fixture) = fixture_header(&fixture);
    let h12 = arbitrary_header(12);
    let (mut guard, fetcher, dir) = make_guard(
        "p3-a2-chainlock-accept",
        vec![(Hash256::ZERO, fixture.clone())],
        &h12,
    );
    let ps = peers();
    // Height 4 = 12 - 8: the SML fetch verifies against our h1 there; the
    // clsig itself pins h12.
    let pairs = vec![(4u64, h1), (12u64, h12)];
    let source = SliceHeaders::new(&pairs);
    let sel = selected(&fixture, 12);
    let sig = sign_clsig(&sk, 12, &h12.hash(), &sel);
    let c = clsig(12, h12.hash(), sig);
    let accepted = guard.check(&c, &source, &ps).await.unwrap();
    assert_eq!(accepted.block_hash, h12.hash());
    assert_eq!(accepted.height, 12);
    assert_eq!(guard.last_accepted(), 12);
    assert!(guard.is_live(12));
    // The §3.9 pool was fetched from the stub (at least one mnlistdiff).
    assert!(fetcher.call_count() >= 1);
    // The row landed in the chainlocks table.
    let conn = Connection::open(dir.path().join("chain.sqlite")).unwrap();
    let n: i64 = conn
        .query_row("SELECT COUNT(*) FROM chainlocks", [], |r| r.get(0))
        .unwrap();
    assert!(n >= 1, "expected a chainlocks row, found {n}");
}

#[tokio::test]
async fn reject_unknown_header() {
    let (sk, pk) = test_keypair();
    let q1 = Hash256::of(b"p3-a2-synthetic-q1");
    let q2 = Hash256::of(b"p3-a2-synthetic-q2");
    let mut fixture = load_full();
    synthetic_quorums(&mut fixture, pk, &[q1, q2]);
    let (h1, fixture) = fixture_header(&fixture);
    let h12 = arbitrary_header(12);
    let (mut guard, _fetcher, _dir) = make_guard(
        "p3-a2-chainlock-unknown",
        vec![(Hash256::ZERO, fixture.clone())],
        &h12,
    );
    let ps = peers();
    let pairs = vec![(4u64, h1), (12u64, h12)];
    let source = SliceHeaders::new(&pairs);
    // Height 99 is not in the header source.
    let sel = selected(&fixture, 99);
    let c = clsig(99, h12.hash(), sign_clsig(&sk, 99, &h12.hash(), &sel));
    let err = guard.check(&c, &source, &ps).await.unwrap_err();
    assert!(
        matches!(err, ChainLockError::UnknownHeader { n_height: 99 }),
        "got {err:?}"
    );
    assert_eq!(guard.last_accepted(), 0);
}

#[tokio::test]
async fn reject_header_mismatch() {
    let (sk, pk) = test_keypair();
    let q1 = Hash256::of(b"p3-a2-synthetic-q1");
    let q2 = Hash256::of(b"p3-a2-synthetic-q2");
    let mut fixture = load_full();
    synthetic_quorums(&mut fixture, pk, &[q1, q2]);
    let (h1, fixture) = fixture_header(&fixture);
    let h12 = arbitrary_header(12);
    let (mut guard, _fetcher, _dir) = make_guard(
        "p3-a2-chainlock-mismatch",
        vec![(Hash256::ZERO, fixture.clone())],
        &h12,
    );
    let ps = peers();
    let pairs = vec![(4u64, h1), (12u64, h12)];
    let source = SliceHeaders::new(&pairs);
    let sel = selected(&fixture, 12);
    let sig = sign_clsig(&sk, 12, &h12.hash(), &sel);
    // Same height, wrong block hash: our header at 12 is h12.
    let c = clsig(12, Hash256::of(b"p3-a2-mismatch-block"), sig);
    let err = guard.check(&c, &source, &ps).await.unwrap_err();
    assert!(
        matches!(err, ChainLockError::HeaderMismatch { n_height: 12 }),
        "got {err:?}"
    );
}

#[tokio::test]
async fn reject_bad_signature() {
    // The ORIGINAL vector: real quorums, real (unforgeable) public keys. A
    // well-formed signature by a different key must fail verification.
    let (sk, _pk) = test_keypair();
    let fixture = load_full();
    let (h1, fixture) = fixture_header(&fixture);
    let h12 = arbitrary_header(12);
    let (mut guard, _fetcher, _dir) = make_guard(
        "p3-a2-chainlock-badsig",
        vec![(Hash256::ZERO, fixture.clone())],
        &h12,
    );
    let ps = peers();
    let pairs = vec![(4u64, h1), (12u64, h12)];
    let source = SliceHeaders::new(&pairs);
    let sel = selected(&fixture, 12);
    // Signed with our key, but the pool holds the captured quorums' keys.
    let sig = sign_clsig(&sk, 12, &h12.hash(), &sel);
    let c = clsig(12, h12.hash(), sig);
    let err = guard.check(&c, &source, &ps).await.unwrap_err();
    assert!(matches!(err, ChainLockError::BadSignature), "got {err:?}");
    assert_eq!(guard.last_accepted(), 0);
}

#[tokio::test]
async fn reject_wrong_pool_size() {
    let (_sk, pk) = test_keypair();
    let q1 = Hash256::of(b"p3-a2-synthetic-q1");
    let q2 = Hash256::of(b"p3-a2-synthetic-q2");
    let q3 = Hash256::of(b"p3-a2-synthetic-q3");
    let mut fixture = load_full();
    synthetic_quorums(&mut fixture, pk, &[q1, q2, q3]);
    let (h1, fixture) = fixture_header(&fixture);
    let h12 = arbitrary_header(12);
    let (mut guard, _fetcher, _dir) = make_guard(
        "p3-a2-chainlock-pool",
        vec![(Hash256::ZERO, fixture.clone())],
        &h12,
    );
    let ps = peers();
    let pairs = vec![(4u64, h1), (12u64, h12)];
    let source = SliceHeaders::new(&pairs);
    // Three type-100 quorums vs regtest pool 2 — rejected before any
    // signature verification.
    let c = clsig(12, h12.hash(), [0u8; 96]);
    let err = guard.check(&c, &source, &ps).await.unwrap_err();
    assert!(
        matches!(
            err,
            ChainLockError::PoolSize {
                llmq_type: 100,
                got: 3,
                want: 2
            }
        ),
        "got {err:?}"
    );
}

#[tokio::test]
async fn accept_undersized_pool() {
    // Core signs with fewer than signingActiveQuorumCount when fewer quorums
    // exist — the regtest harness forms exactly one, and Core accepts its
    // ChainLocks. An undersized pool must therefore verify, not error.
    let (sk, pk) = test_keypair();
    let q1 = Hash256::of(b"p3-a2-synthetic-q1");
    let mut fixture = load_full();
    synthetic_quorums(&mut fixture, pk, &[q1]);
    let (h1, fixture) = fixture_header(&fixture);
    let h12 = arbitrary_header(12);
    let (mut guard, _fetcher, _dir) = make_guard(
        "p3-a2-chainlock-smallpool",
        vec![(Hash256::ZERO, fixture.clone())],
        &h12,
    );
    let ps = peers();
    let pairs = vec![(4u64, h1), (12u64, h12)];
    let source = SliceHeaders::new(&pairs);
    // One type-100 quorum vs regtest pool 2: Core-faithful acceptance.
    let sel = selected(&fixture, 12);
    let sig = sign_clsig(&sk, 12, &h12.hash(), &sel);
    let c = clsig(12, h12.hash(), sig);
    let accepted = guard.check(&c, &source, &ps).await.unwrap();
    assert_eq!(accepted.height, 12);
    assert_eq!(guard.last_accepted(), 12);
}

#[tokio::test]
async fn reject_lower_height() {
    let (sk, pk) = test_keypair();
    let q1 = Hash256::of(b"p3-a2-synthetic-q1");
    let q2 = Hash256::of(b"p3-a2-synthetic-q2");
    let mut d = load_full();
    synthetic_quorums(&mut d, pk, &[q1, q2]);
    let (h1, d) = fixture_header(&d);
    // A null incremental diff from h1 to h1: same block, empty delta — all
    // committed roots still match, so apply_diff accepts it off a state that
    // already holds h1.
    let mut d_inc = d.clone();
    d_inc.base_block_hash = h1.hash();
    d_inc.deleted_mns.clear();
    d_inc.mn_list.clear();
    d_inc.deleted_quorums.clear();
    d_inc.new_quorums.clear();
    let h11 = arbitrary_header(11);
    let h12 = arbitrary_header(12);
    let dir = Tmp::new("p3-a2-chainlock-lower");
    let store = Store::open_cold(dir.path(), 0).unwrap();
    let fetcher = StubFetcher::new(vec![(Hash256::ZERO, d.clone()), (h1.hash(), d_inc)]);
    let ps = peers();
    // The wallet had already synced the diff block (height 1) before any
    // ChainLock, so the quorums are recorded at mined height 1 — inside the
    // pool window of both 12 (start 4) and 11 (start 3).
    SmlSync::with_fetcher(fetcher.clone())
        .state_at(store.db(), &SliceHeaders::new(&[(1u64, h1)]), 1, &ps)
        .await
        .unwrap();
    let mut chain = HeaderChain::new();
    chain.connect(&h12).unwrap();
    let mut guard = ChainLockGuard::with_sync(
        &REGTEST,
        store,
        chain,
        SmlSync::with_fetcher(fetcher.clone()),
    )
    .unwrap();
    let pairs = vec![(3u64, h1), (4u64, h1), (11u64, h11), (12u64, h12)];
    let source = SliceHeaders::new(&pairs);
    // Accept 12 first.
    let sel12 = selected(&d, 12);
    let c12 = clsig(12, h12.hash(), sign_clsig(&sk, 12, &h12.hash(), &sel12));
    guard.check(&c12, &source, &ps).await.unwrap();
    assert_eq!(guard.last_accepted(), 12);
    // Then 11: valid signature, but below the last accepted ChainLock.
    let sel11 = selected(&d, 11);
    let c11 = clsig(11, h11.hash(), sign_clsig(&sk, 11, &h11.hash(), &sel11));
    let err = guard.check(&c11, &source, &ps).await.unwrap_err();
    assert!(
        matches!(
            err,
            ChainLockError::LowerHeight {
                n_height: 11,
                last: 12
            }
        ),
        "got {err:?}"
    );
}

#[tokio::test]
async fn live_boundary_at_24_blocks() {
    let (sk, pk) = test_keypair();
    let q1 = Hash256::of(b"p3-a2-synthetic-q1");
    let q2 = Hash256::of(b"p3-a2-synthetic-q2");
    let mut fixture = load_full();
    synthetic_quorums(&mut fixture, pk, &[q1, q2]);
    let (h1, fixture) = fixture_header(&fixture);
    let h12 = arbitrary_header(12);
    let (mut guard, _fetcher, _dir) = make_guard(
        "p3-a2-chainlock-live",
        vec![(Hash256::ZERO, fixture.clone())],
        &h12,
    );
    let ps = peers();
    let pairs = vec![(4u64, h1), (12u64, h12)];
    let source = SliceHeaders::new(&pairs);
    assert_eq!(guard.live_status(0), LiveStatus::NotLive { last_height: 0 });
    let sel = selected(&fixture, 12);
    let sig = sign_clsig(&sk, 12, &h12.hash(), &sel);
    let c = clsig(12, h12.hash(), sig);
    guard.check(&c, &source, &ps).await.unwrap();
    // cl_live_window = 24: gap 24 is live, 25 is not.
    assert_eq!(guard.live_status(12 + 24), LiveStatus::Live);
    assert_eq!(
        guard.live_status(12 + 25),
        LiveStatus::NotLive { last_height: 12 }
    );
    assert!(guard.is_live(36));
    assert!(!guard.is_live(37));
}
