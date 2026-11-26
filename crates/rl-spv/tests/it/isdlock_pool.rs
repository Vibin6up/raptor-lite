//! P6-X16: the isdlock quorum pool is Core's pool at each pass height, even
//! when the wallet first saw the quorums at a LATER height.
//!
//! Core, on a plain full node (no recovered sigs: only smartnode quorum-relay
//! members ask for them, `evo/mnauth.cpp:200-208`), verifies an isdlock in
//! `CInstantSendManager::ProcessPendingInstantSendLocks`
//! (`quorums_instantsend.cpp:866` and `:879`): pass 1 selects at
//! `signHeight - 0`, pass 2 at `signHeight - dkgInterval`; each pass scores
//! the newest `signingActiveQuorumCount` commitments mined at or below that
//! height (`SelectQuorumForSigning`, `quorums_signing.cpp:996-1028`) and takes
//! exactly one quorum. The signer selected at `tip - 8`
//! (`SIGN_HEIGHT_OFFSET`, `quorums_signing.cpp:892`); the verifier has no
//! `- 8` pass.
//!
//! The wallet's pool at a height is the verified SML state at that height. Its
//! `quorums` table stamps each quorum with the height of the diff that first
//! listed it, which for a wallet that synced late is ABOVE the pass height.
//! Before P6-X16 the pool filter `mined_height <= pass height` then dropped
//! quorums Core scores: a valid lock was rejected (pass 2 saw an empty or
//! partial pool), and a lock signed by the wrong pool member could verify
//! (the right member was filtered out). `SmlSync::quorums_at` now caps the
//! reported height at the asked height.
//!
//! Heights follow the failing rl-cli gate run (P6-W33): tip 885, cycle 870,
//! regtest `LLMQ_5_60` (type 100, pool 2, dkgInterval 30).
#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use dash_pkc::bls::{BlsScChia, BlsSecretKey};
use rl_p2p::PartialMerkleTree as WirePmt;
use rl_p2p::finality::IsdLock;
use rl_p2p::mn::MnListDiff;
use rl_p2p::peer::transport::Endpoint;
use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};
use rl_primitives::hash::Hash256;
use rl_primitives::special::{QuorumCommitment, quorum_merkle_root};
use rl_primitives::tx::{CoinbaseV2, OutPoint};
use rl_spv::mempool::islock::{IsdLockCheck, IsdLockChecker};
use rl_spv::params::REGTEST_INSTANTSEND_LLMQ;
use rl_spv::sml::fetch::MnListFetcher;
use rl_spv::sml::{
    SliceHeaders, SmlError, SmlHeaderSource, SmlSync, cbtx_proof_root, latest_row_header,
};
use rl_spv::store::Store;
use rl_spv::store::migrations::migrate;
use rusqlite::Connection;
use serde_json::Value;

const IS_TYPE: u8 = 100;
const TIP: u64 = 885;

/// One test quorum: a name-derived hash and its own key, so a lock signed by
/// one quorum never verifies against another.
struct Q {
    hash: Hash256,
    sk: BlsSecretKey<BlsScChia>,
    pk: [u8; 48],
}

/// Test-only quorum key (a fixed scalar below the group order; not a real
/// smartnode key).
fn quorum(tag: u8) -> Q {
    let sk = BlsSecretKey::<BlsScChia>::from_bytes(&[tag; 32]).unwrap();
    let pk = sk.public_key().to_bytes();
    Q {
        hash: Hash256::of(&[b'q', tag]),
        sk,
        pk,
    }
}

fn hex_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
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

/// A full (zero-base) diff whose quorum set is exactly `pool`, with the
/// coinbase quorum root and the coinbase proof rebuilt for it, plus the
/// header at `height` that commits to it — the same construction as
/// `chainlock.rs`'s `synthetic_quorums`, with one key per quorum.
fn state_block(height: u64, pool: &[&Q]) -> (BlockHeader, MnListDiff) {
    state_block_after(Hash256::ZERO, height, pool)
}

/// [`state_block`] whose header links to `prev` (a stored chain).
fn state_block_after(prev: Hash256, height: u64, pool: &[&Q]) -> (BlockHeader, MnListDiff) {
    let mut d = load_full();
    let template = d.new_quorums[0].clone();
    d.new_quorums = pool
        .iter()
        .map(|q| {
            let mut c = template.clone();
            c.llmq_type = IS_TYPE;
            c.quorum_hash = q.hash;
            c.quorum_public_key = q.pk;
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
    let mut dec = Decoder::new(&d.cb_tx.extra);
    let mut cb = CoinbaseV2::decode(&mut dec).unwrap();
    cb.merkle_root_quorums = quorum_merkle_root(&commitments);
    let mut e = Encoder::new();
    cb.encode(&mut e).unwrap();
    d.cb_tx.extra = e.finish();
    let mut e = Encoder::new();
    d.cb_tx.encode(&mut e).unwrap();
    d.mtree = WirePmt {
        total_transactions: 1,
        hashes: vec![Hash256::of(&e.finish())],
        node_flags: vec![0x01],
    };
    let header = BlockHeader {
        version: 2,
        prev_block: prev,
        merkle_root: cbtx_proof_root(&d).unwrap(),
        time: u32::try_from(height).unwrap(),
        bits: 0x207f_ffff,
        nonce: 0,
    };
    d.block_hash = header.hash();
    (header, d)
}

/// Serves the full diff for the asked block (every fetch in these tests is a
/// zero-base full list: the store holds no periodic row below the tip).
#[derive(Clone)]
struct ByBlock(Arc<Vec<MnListDiff>>);

impl MnListFetcher for ByBlock {
    fn fetch_diff<'a>(
        &'a self,
        _endpoint: &'a Endpoint,
        base: Hash256,
        block: Hash256,
    ) -> Pin<Box<dyn Future<Output = Result<MnListDiff, SmlError>> + Send + 'a>>
    where
        Self: 'a,
    {
        let found = (base == Hash256::ZERO)
            .then(|| self.0.iter().find(|d| d.block_hash == block).cloned())
            .flatten();
        Box::pin(async move { found.ok_or(SmlError::NoPeers) })
    }
}

fn peers() -> Vec<Endpoint> {
    vec![Endpoint::new("127.0.0.1", 10226)]
}

fn migrated_db() -> Connection {
    let conn = Connection::open(":memory:").unwrap();
    migrate(&conn).unwrap();
    conn
}

/// The chain as the wallet's peers serve it: `(height, quorums active at
/// that height)`, ascending.
struct Chain {
    pairs: Vec<(u64, BlockHeader)>,
    fetcher: ByBlock,
}

fn chain(states: &[(u64, &[&Q])]) -> Chain {
    let mut pairs = Vec::new();
    let mut diffs = Vec::new();
    for (height, pool) in states {
        let (header, diff) = state_block(*height, pool);
        pairs.push((*height, header));
        diffs.push(diff);
    }
    Chain {
        pairs,
        fetcher: ByBlock(Arc::new(diffs)),
    }
}

fn request_id(inputs: &[OutPoint]) -> [u8; 32] {
    let inputs: Vec<rl_bls::IsdLockInput> = inputs
        .iter()
        .map(|op| rl_bls::IsdLockInput {
            txid: *op.txid.as_bytes(),
            index: op.vout,
        })
        .collect();
    rl_bls::islock_request_id(&inputs)
}

/// Core's scored pick among `pool` for `request_id`
/// (`SelectQuorumForSigning`: lowest `SHA256d(type ‖ quorumHash ‖ id)`).
fn pick(request_id: &[u8; 32], pool: &[&Q]) -> Hash256 {
    let qs: Vec<rl_bls::Quorum> = pool
        .iter()
        .map(|q| rl_bls::Quorum {
            llmq_type: IS_TYPE,
            quorum_hash: *q.hash.as_bytes(),
            activation_height: 0,
            mined_height: 0,
            public_key: q.pk,
        })
        .collect();
    let sel = rl_bls::select_signing_quorum_start(IS_TYPE, 0, request_id, &qs, pool.len()).unwrap();
    Hash256::from_stored(sel.quorum_hash)
}

/// The first single-input spend whose request id satisfies `want` — the
/// score order is a hash, so the tests search for the order they need.
fn inputs_where(want: impl Fn(&[u8; 32]) -> bool) -> Vec<OutPoint> {
    (0u32..10_000)
        .map(|vout| {
            vec![OutPoint {
                txid: Hash256::from_stored([0x5a; 32]),
                vout,
            }]
        })
        .find(|inputs| want(&request_id(inputs)))
        .expect("some outpoint index gives the wanted score order")
}

/// An isdlock for `inputs`, signed by `signer`'s quorum key.
fn lock_signed_by(signer: &Q, inputs: Vec<OutPoint>) -> IsdLock {
    let txid = Hash256::from_stored([0x77; 32]);
    let sign_hash = rl_bls::build_sign_hash(
        IS_TYPE,
        signer.hash.as_bytes(),
        &request_id(&inputs),
        txid.as_bytes(),
    );
    IsdLock {
        version: 1,
        inputs,
        txid,
        // The checker takes the cycle block's HEIGHT from its caller.
        cycle_hash: Hash256::from_stored([0xc7; 32]),
        signature: signer.sk.sign_digest(&sign_hash).to_bytes(),
    }
}

/// A wallet whose first smartnode-list sync was at the tip (885) — it has
/// recorded every quorum of that list at 885 — checks `isd`.
async fn check_after_first_sync_at_tip(
    c: &Chain,
    isd: &IsdLock,
    cycle_height: u64,
) -> IsdLockCheck {
    let db = migrated_db();
    let headers = SliceHeaders::new(&c.pairs);
    let sml = SmlSync::with_fetcher(c.fetcher.clone());
    let p = peers();
    let (state, _) = sml
        .state_at(&db, &headers, TIP, &p)
        .await
        .expect("first sync at the tip");
    assert_eq!(u64::from(state.height()), TIP);
    let checker = IsdLockChecker {
        is_llmq: REGTEST_INSTANTSEND_LLMQ,
        sml: &sml,
        db: &db,
        headers: &headers,
        peers: &p,
    };
    checker
        .check(isd, cycle_height, TIP)
        .await
        .expect("check runs")
}

fn verified(q: &Q) -> IsdLockCheck {
    IsdLockCheck::Verified {
        quorum_hash: *q.hash.as_bytes(),
    }
}

/// The failing gate run. Quorum C (cycle 870) is mined in 880..=885, so the
/// pool at 885 is {C, A}; the signers, at 885 - 8 = 877, scored {A, B} — and
/// {A, B} is also the pool at 885 - 30 = 855, which is why Core's pass 2
/// accepts the lock. The wallet first synced at 885, so its table says A was
/// "mined at 885": the old filter emptied A out of the 855 pool.
#[tokio::test]
async fn late_synced_wallet_accepts_the_lock_core_accepts_in_pass_2() {
    let (a, b, c) = (quorum(11), quorum(12), quorum(13));
    let chain = chain(&[(855, &[&a, &b]), (TIP, &[&c, &a])]);
    // Pass 1 scores C first (not the signer); signers and pass 2 score A first.
    let inputs = inputs_where(|id| pick(id, &[&c, &a]) == c.hash && pick(id, &[&a, &b]) == a.hash);
    let isd = lock_signed_by(&a, inputs);
    assert_eq!(
        check_after_first_sync_at_tip(&chain, &isd, 870).await,
        verified(&a),
        "Core accepts this lock in pass 2 (pool at 855 = the signers' pool at 877)"
    );
}

/// The other face of the same filter: with A dropped from the 855 pool, the
/// old code scored B alone and took a lock signed by B — a pool member, but
/// not the quorum Core's pass 2 selects (A). Core rejects it; so must we.
#[tokio::test]
async fn late_synced_wallet_rejects_a_lock_from_the_unselected_pool_member() {
    let (a, b, c) = (quorum(11), quorum(12), quorum(13));
    let chain = chain(&[(855, &[&a, &b]), (TIP, &[&c, &a])]);
    let inputs = inputs_where(|id| pick(id, &[&a, &b]) == a.hash);
    let isd = lock_signed_by(&b, inputs);
    assert_eq!(
        check_after_first_sync_at_tip(&chain, &isd, 870).await,
        IsdLockCheck::Rejected,
        "Core's pass 1 scores {{C, A}} and pass 2 selects A: B's signature verifies in neither"
    );
}

/// A lock from an older cycle: `cycle + dkgInterval < tip`, so Core pins the
/// sign height at `cycle + dkgInterval - 1` = 869, below the wallet's first
/// sync. Pass 1's pool at 869 is {A, B}; the old filter dropped A ("mined at
/// 885") and missed the lock in both passes.
#[tokio::test]
async fn late_synced_wallet_accepts_an_older_cycle_lock_in_pass_1() {
    let (a, b, b0, c) = (quorum(11), quorum(12), quorum(14), quorum(13));
    let chain = chain(&[(839, &[&b, &b0]), (869, &[&a, &b]), (TIP, &[&c, &a])]);
    let inputs = inputs_where(|id| pick(id, &[&a, &b]) == a.hash);
    let isd = lock_signed_by(&a, inputs);
    assert_eq!(
        check_after_first_sync_at_tip(&chain, &isd, 840).await,
        verified(&a),
        "sign height 869: Core's pass 1 scores {{A, B}} and selects A"
    );
}

/// The window P6-W33 described — and Core's answer to it is NO. A was mined
/// late (860) and C early (882), 22 blocks apart: the signers at 877 scored
/// {A, B} and A signed, but pass 1 (885: {C, A}) selects C and pass 2
/// (855: {B, B0}) has no A. A plain Core node drops this lock; the wallet
/// must not be wider (no pass at `signHeight - 8`). The chain serves the
/// 877 state so a wallet that did look there would find A and fail this test.
#[tokio::test]
async fn lock_from_the_tip_minus_8_pool_alone_is_rejected_like_core() {
    let (a, b, b0, c) = (quorum(11), quorum(12), quorum(14), quorum(13));
    let chain = chain(&[(855, &[&b, &b0]), (877, &[&a, &b]), (TIP, &[&c, &a])]);
    let inputs = inputs_where(|id| pick(id, &[&c, &a]) == c.hash && pick(id, &[&a, &b]) == a.hash);
    let isd = lock_signed_by(&a, inputs);
    assert_eq!(
        check_after_first_sync_at_tip(&chain, &isd, 870).await,
        IsdLockCheck::Rejected,
        "neither Core pass selects A: only the signers' tip - 8 pool does"
    );
}

/// Same late-A / early-C chain, but the score order makes A the pick of both
/// the signers' pool {A, B} and pass 1's pool {C, A}: Core accepts in pass 1.
#[tokio::test]
async fn lock_inside_8_blocks_of_a_new_quorum_is_accepted_when_pass_1_selects_the_signer() {
    let (a, b, b0, c) = (quorum(11), quorum(12), quorum(14), quorum(13));
    let chain = chain(&[(855, &[&b, &b0]), (877, &[&a, &b]), (TIP, &[&c, &a])]);
    let inputs = inputs_where(|id| pick(id, &[&c, &a]) == a.hash && pick(id, &[&a, &b]) == a.hash);
    let isd = lock_signed_by(&a, inputs);
    assert_eq!(
        check_after_first_sync_at_tip(&chain, &isd, 870).await,
        verified(&a),
        "pass 1 at 885 scores {{C, A}} and selects A"
    );
}

/// The cap itself: a quorum the wallet recorded at 885 is reported as mined
/// at or below the asked height when it is active there.
#[tokio::test]
async fn quorums_at_never_reports_a_mined_height_above_the_asked_height() {
    let (a, b, c) = (quorum(11), quorum(12), quorum(13));
    let chain = chain(&[(855, &[&a, &b]), (TIP, &[&c, &a])]);
    let db = migrated_db();
    let headers = SliceHeaders::new(&chain.pairs);
    let sml = SmlSync::with_fetcher(chain.fetcher.clone());
    let p = peers();
    let at_tip = sml
        .quorums_at(&db, &headers, IS_TYPE, TIP, &p)
        .await
        .expect("tip pool");
    assert!(
        at_tip.iter().all(|q| q.mined_height == 885),
        "first seen at 885: {at_tip:?}"
    );
    let back = sml
        .quorums_at(&db, &headers, IS_TYPE, 855, &p)
        .await
        .expect("pool at 855");
    assert_eq!(back.len(), 2);
    assert!(
        back.iter().all(|q| q.mined_height <= 855),
        "active at 855 means mined at or before 855: {back:?}"
    );
}

// P6-X18: the cap above holds only if the state at a height is the state of
// OUR block at that height. A snapshot saved on a block that a reorg then
// replaced is the other fork's list, so the SML store must never serve it.

fn hashes(pool: &[rl_bls::Quorum]) -> Vec<[u8; 32]> {
    pool.iter().map(|q| q.quorum_hash).collect()
}

/// The wallet saved the list at block A (885); a reorg made block B our
/// header at 885, and B's list holds a different quorum. The pool at 885 is
/// B's (fetched and verified against B's header), never A's stored one.
#[tokio::test]
async fn a_snapshot_on_a_reorged_out_block_is_not_served() {
    let (a, b) = (quorum(21), quorum(22));
    let fork = chain(&[(TIP, &[&a])]);
    let ours = chain(&[(TIP, &[&b])]);
    let db = migrated_db();
    let p = peers();
    let (saved, _) = SmlSync::with_fetcher(fork.fetcher.clone())
        .state_at(&db, &SliceHeaders::new(&fork.pairs), TIP, &p)
        .await
        .expect("snapshot at block A");
    assert_eq!(saved.block_hash(), fork.pairs[0].1.hash());

    let headers = SliceHeaders::new(&ours.pairs);
    let sml = SmlSync::with_fetcher(ours.fetcher.clone());
    let pool = sml
        .quorums_at(&db, &headers, IS_TYPE, TIP, &p)
        .await
        .expect("pool at 885 on our chain");
    assert_eq!(
        hashes(&pool),
        vec![*b.hash.as_bytes()],
        "block B's pool, not the reorged-out block A's"
    );
}

/// The same reorged-out snapshot one block below the asked height: Core
/// refuses a diff from a block off its active chain (the stub serves full
/// lists only), so the wallet starts from the full list, and that state
/// replaces the stale latest row.
#[tokio::test]
async fn a_reorged_out_snapshot_is_not_a_diff_base() {
    let (a, b, c) = (quorum(23), quorum(24), quorum(25));
    let fork = chain(&[(TIP - 1, &[&a])]);
    let ours = chain(&[(TIP - 1, &[&b]), (TIP, &[&b, &c])]);
    let db = migrated_db();
    let p = peers();
    SmlSync::with_fetcher(fork.fetcher.clone())
        .state_at(&db, &SliceHeaders::new(&fork.pairs), TIP - 1, &p)
        .await
        .expect("snapshot at block A (884)");

    let headers = SliceHeaders::new(&ours.pairs);
    let sml = SmlSync::with_fetcher(ours.fetcher.clone());
    let pool = sml
        .quorums_at(&db, &headers, IS_TYPE, TIP, &p)
        .await
        .expect("pool at 885 on our chain");
    let mut want = vec![*b.hash.as_bytes(), *c.hash.as_bytes()];
    want.sort_unstable();
    let mut got = hashes(&pool);
    got.sort_unstable();
    assert_eq!(got, want);
    let (latest, fetched) = sml
        .state_at(&db, &headers, TIP, &p)
        .await
        .expect("state at 885");
    assert!(!fetched, "the 885 state was saved as the latest row");
    assert_eq!(latest.block_hash(), ours.pairs[1].1.hash());
    let back = sml
        .quorums_at(&db, &headers, IS_TYPE, TIP - 1, &p)
        .await
        .expect("pool at 884 on our chain");
    assert_eq!(hashes(&back), vec![*b.hash.as_bytes()]);
}

// P6-X25: liveness around a stale latest row (X18-R notes 1, 2 and 4). Each
// case failed closed before (a wasted fetch or a stalled round, never a wrong
// state); these pin the repairs.

/// X18-R note 1: the reorged-out latest row sits at exactly the asked height.
/// The verified state replaces it, so the next call at that height is served
/// from the store instead of fetching the full list again.
#[tokio::test]
async fn a_stale_latest_row_at_the_asked_height_is_replaced() {
    let (a, b) = (quorum(31), quorum(32));
    let fork = chain(&[(TIP, &[&a])]);
    let ours = chain(&[(TIP, &[&b])]);
    let db = migrated_db();
    let p = peers();
    SmlSync::with_fetcher(fork.fetcher.clone())
        .state_at(&db, &SliceHeaders::new(&fork.pairs), TIP, &p)
        .await
        .expect("snapshot at block A");

    let headers = SliceHeaders::new(&ours.pairs);
    let sml = SmlSync::with_fetcher(ours.fetcher.clone());
    let (first, fetched) = sml
        .state_at(&db, &headers, TIP, &p)
        .await
        .expect("state at 885 on our chain");
    assert!(fetched, "the stale row is never served");
    assert_eq!(first.block_hash(), ours.pairs[0].1.hash());
    let (again, fetched) = sml
        .state_at(&db, &headers, TIP, &p)
        .await
        .expect("state at 885 again");
    assert!(!fetched, "the verified state replaced the stale row at 885");
    assert_eq!(again.block_hash(), ours.pairs[0].1.hash());
}

/// A header source that answers the first `header_at` with `held` and every
/// later one with `later` (a source that changes between two reads).
struct TwoFaced {
    held: BlockHeader,
    later: BlockHeader,
    calls: AtomicUsize,
}

impl SmlHeaderSource for TwoFaced {
    fn header_at(&self, _height: u64) -> Option<BlockHeader> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            Some(self.held)
        } else {
            Some(self.later)
        }
    }
}

/// X18-R note 4: `state_at` serves a stored row only when its block hash is
/// the header THIS call holds, not whatever a second `header_at` returns.
/// Here the second read names the reorged-out block the row was saved on.
#[tokio::test]
async fn a_row_is_served_only_against_the_header_state_at_holds() {
    let (a, b) = (quorum(33), quorum(34));
    let fork = chain(&[(TIP, &[&a])]);
    let ours = chain(&[(TIP, &[&b])]);
    let db = migrated_db();
    let p = peers();
    SmlSync::with_fetcher(fork.fetcher.clone())
        .state_at(&db, &SliceHeaders::new(&fork.pairs), TIP, &p)
        .await
        .expect("snapshot at block A");

    let headers = TwoFaced {
        held: ours.pairs[0].1,
        later: fork.pairs[0].1,
        calls: AtomicUsize::new(0),
    };
    let (state, fetched) = SmlSync::with_fetcher(ours.fetcher.clone())
        .state_at(&db, &headers, TIP, &p)
        .await
        .expect("state at 885 on our chain");
    assert!(
        fetched,
        "block A's row does not match the header state_at holds"
    );
    assert_eq!(state.block_hash(), ours.pairs[0].1.hash());
}

/// A scratch directory removed on drop.
struct Tmp(PathBuf);

impl Tmp {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "p6-x25-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// X18-R note 2: the live SML phase hands `state_at` one `(target, header)`
/// pair (and the ChainLock window `nHeight - 8 ..= nHeight`), so a stale
/// latest row BELOW the target used to stay the diff base: Core refuses a
/// base off its chain, and every round failed until an isdlock check saved
/// forward. `latest_row_header` gives those callers the row's own header, so
/// the row is skipped, the full list verifies, and the state is saved.
#[tokio::test]
async fn a_sparse_caller_skips_a_stale_latest_row_below_its_target() {
    const LOW: u64 = TIP - 9;
    let (a, b, c) = (quorum(35), quorum(36), quorum(37));
    let fork = chain(&[(LOW, &[&a])]);
    // Our stored chain LOW..=TIP: the list at LOW is {B}, at TIP {B, C}.
    let (low_hdr, low_diff) = state_block(LOW, &[&b]);
    let mut stored = vec![low_hdr];
    for h in LOW + 1..TIP {
        stored.push(BlockHeader {
            version: 2,
            prev_block: stored.last().unwrap().hash(),
            merkle_root: Hash256::ZERO,
            time: u32::try_from(h).unwrap(),
            bits: 0x207f_ffff,
            nonce: 0,
        });
    }
    let (tip_hdr, tip_diff) = state_block_after(stored.last().unwrap().hash(), TIP, &[&b, &c]);
    stored.push(tip_hdr);
    let dir = Tmp::new("sparse");
    let mut store = Store::open_cold(&dir.0, LOW).unwrap();
    for hdr in &stored {
        store.append(hdr).unwrap();
    }
    let p = peers();
    SmlSync::with_fetcher(fork.fetcher.clone())
        .state_at(store.db(), &SliceHeaders::new(&fork.pairs), LOW, &p)
        .await
        .expect("snapshot at the reorged-out block at 876");

    let sml = SmlSync::with_fetcher(ByBlock(Arc::new(vec![low_diff, tip_diff])));
    // The live SML phase's pairs, as `LiveSpv::sml` builds them.
    let target = store.read_header(TIP).unwrap();
    let mut pairs = vec![(TIP, target)];
    if let Some(base) = latest_row_header(&mut store, TIP) {
        pairs.insert(0, base);
    }
    let (state, fetched) = sml
        .state_at(store.db(), &SliceHeaders::new(&pairs), TIP, &p)
        .await
        .expect("the stale row is no diff base: the full list verifies");
    assert!(fetched);
    assert_eq!(state.block_hash(), tip_hdr.hash());
    let (_, fetched) = sml
        .state_at(store.db(), &SliceHeaders::new(&[(TIP, target)]), TIP, &p)
        .await
        .expect("the next round at 885");
    assert!(!fetched, "the verified state was saved as the latest row");
}

/// P6-X25-R: the held-header comparison leaves height 0 alone. The fresh
/// state has no block hash, so comparing it with the genesis header would
/// turn "nothing to fetch" into a fetch no peer can answer with a list; the
/// live SML phase asks for height 0 while the tip is below FINALITY_DELAY.
#[tokio::test]
async fn height_zero_is_the_fresh_state_without_a_fetch() {
    let db = migrated_db();
    let genesis = BlockHeader {
        version: 2,
        prev_block: Hash256::ZERO,
        merkle_root: Hash256::ZERO,
        time: 1,
        bits: 0x207f_ffff,
        nonce: 0,
    };
    let (state, fetched) = SmlSync::with_fetcher(ByBlock(Arc::new(vec![])))
        .state_at(&db, &SliceHeaders::new(&[(0, genesis)]), 0, &peers())
        .await
        .expect("the fresh state at height 0");
    assert!(!fetched, "height 0 needs no fetch");
    assert_eq!(state.height(), 0);
}
