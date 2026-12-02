//! PoW verification policy engine — the policy matrix (card P2-A4,
//! PLAN §5.5/§5.13, ADR-0002).
//!
//! Policy rows under test:
//! - bad PoW **inside** the tip window is rejected by the synchronous
//!   gate before the header counts toward "synced";
//! - the bad-diffbits (nBits) check runs on **every** header, pre- and
//!   post-checkpoint, before any GhostRider gate;
//! - bad PoW **outside** the window is accepted at the gate, then the
//!   background audit fails it → ban hook fires + branch-drop flagged;
//! - fork-drop cancels pending audits (no hang, no zombie results);
//! - `max(1, cores − 2)` pool-size formula;
//! - the paranoid toggle flips pre-checkpoint coverage to the background
//!   pass;
//! - a smoke test runs the **real** `rl_ghostrider::pow_hash` on three
//!   real mainnet headers (Core-computed vectors) to prove the
//!   `PowHasher` seam is honest — the fake shims below prove the policy
//!   wiring (the real ~30 ms/hash path is too slow for unit tests);
//! - honest `pow_verified_through` across runs (P3-H3, Fable F15 part 2):
//!   a timed-out audit drain leaves the mark below the unfinished
//!   headers, the next run re-audits them, and a non-zero store base
//!   never drops the mark.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rl_p2p::peer::transport::Endpoint;
use rl_primitives::block::{BlockHash, BlockHeader};
use rl_primitives::hash::Hash256;
use rl_spv::live::extend_headers;
use rl_spv::params::{MAINNET, NetworkParams};
use rl_spv::pow::pool::{AuditItem, AuditPool, pool_size, tip_threads_for, tip_window_threads};
use rl_spv::pow::verify::{
    DEFAULT_MAX_TIME_ADJUSTMENT, HeaderClass, MAX_FUTURE_BLOCK_TIME, PeerBanHook, PolicyEngine,
    PolicyError, PowHasher, PowPolicy, SyncBatchItem, SyncContext, header_bytes, pow_within_target,
    wall_time,
};
use rl_spv::pow::{HeaderMeta, ItemResult, PowParams, next_work_required};
use rl_spv::store::{Checkpoint, CheckpointTable, MAINNET as CORE_CPS, Store, U256};
use rl_spv::sync::{PeerTip, RunRequest, SegmentFetcher, SyncDriver, SyncError, SyncMode};

/// The network under test (the only network with embedded checkpoints +
/// shipped difficulty params, P2-A3).
const P: NetworkParams = MAINNET;
const BIT_MAINNET: u32 = 0x1d00_ffff;
const TIP: u64 = 1_400_000;
/// Post-checkpoint (1_352_257) and outside the tip window (≤ 1_399_280).
const OUT_OF_WINDOW: u64 = 1_390_000;
/// Pre-checkpoint.
const PRE_CHECKPOINT: u64 = 1_000;

// --------------------------------------------------------------------------
// Test seams
// --------------------------------------------------------------------------

/// Fake GhostRider: the hash result depends on the header nonce (bytes
/// 76..80 of the preimage). Nonces in `fail` hash to the max u256 (PoW
/// fails); everything else hashes to zero (PoW passes). Records call
/// counts so tests can assert which gate actually ran the oracle.
#[derive(Clone)]
struct FakeHasher {
    fail: Arc<Vec<u32>>,
    calls: Arc<AtomicUsize>,
}

impl FakeHasher {
    fn new(fail: impl Into<Vec<u32>>) -> Self {
        Self {
            fail: Arc::new(fail.into()),
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }
    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl PowHasher for FakeHasher {
    fn pow_hash(&self, header: &[u8; 80]) -> [u8; 32] {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let nonce = u32::from_le_bytes(header[76..80].try_into().unwrap());
        if self.fail.contains(&nonce) {
            [0xff; 32] // max u256 > any target ⇒ BadPoW
        } else {
            [0x00; 32] // zero ≤ any target ⇒ Ok
        }
    }
}

/// Slow fake: sleeps `delay` per hash (models ADR-0002's 30 ms/hash,
/// scaled up for cancellation timing) and records the nonce of every
/// hash in call order. Always passes PoW.
#[derive(Clone)]
struct SlowHasher {
    delay: Duration,
    order: Arc<Mutex<Vec<u32>>>,
}

impl SlowHasher {
    fn new(delay: Duration) -> Self {
        Self {
            delay,
            order: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl PowHasher for SlowHasher {
    fn pow_hash(&self, header: &[u8; 80]) -> [u8; 32] {
        std::thread::sleep(self.delay);
        let nonce = u32::from_le_bytes(header[76..80].try_into().unwrap());
        self.order.lock().unwrap().push(nonce);
        [0x00; 32]
    }
}

/// The production-shape seam impl: the real `rl_ghostrider::pow_hash`.
/// Only the smoke test uses it.
struct RealHasher;

impl PowHasher for RealHasher {
    fn pow_hash(&self, header: &[u8; 80]) -> [u8; 32] {
        *rl_ghostrider::pow_hash(header).inner()
    }
}

/// Recording ban hook (P2-A1 stands in behind the trait).
#[derive(Clone, Default)]
struct RecordingBan {
    calls: Arc<Mutex<Vec<(String, u64)>>>,
}

impl PeerBanHook for RecordingBan {
    fn ban(&self, peer: &str, height: u64) {
        self.calls.lock().unwrap().push((peer.to_string(), height));
    }
}

// --------------------------------------------------------------------------
// Header/window helpers
// --------------------------------------------------------------------------

fn meta(height: u64, bits: u32) -> HeaderMeta {
    HeaderMeta {
        height,
        time: (height * 120) as u32,
        bits,
    }
}

/// Parent window (61 preceding headers, oldest first, parent last) for a
/// header at `height`, all carrying `bits`. Requires `height >= 62`.
fn window(height: u64, bits: u32) -> Vec<HeaderMeta> {
    assert!(height >= 62);
    ((height - 61)..height).map(|h| meta(h, bits)).collect()
}

/// The nBits the A3 engine expects for a header with that parent window —
/// "good" headers carry this so bad-diffbits passes and the test isolates
/// exactly one row of the policy matrix.
fn expected_bits(height: u64, bits: u32) -> u32 {
    next_work_required(&window(height, bits), &PowParams::MAINNET).0
}

fn header(height: u64, bits: u32, nonce: u32) -> BlockHeader {
    BlockHeader {
        version: 2,
        prev_block: Hash256::from_stored([0x42; 32]),
        merkle_root: Hash256::from_stored([0x24; 32]),
        time: (height * 120) as u32,
        bits,
        nonce,
    }
}

/// Gate context for a header at `height` (tip `TIP`), given its parent
/// window.
fn ctx<'a>(w: &'a [HeaderMeta]) -> SyncContext<'a> {
    SyncContext {
        params: &P,
        prior: w,
        tip_height: TIP,
    }
}

// --------------------------------------------------------------------------
// Row 2 — bad PoW inside the tip window: synchronous rejection
// --------------------------------------------------------------------------

#[test]
fn sync_gate_rejects_bad_pow_in_tip_window() {
    let engine = PolicyEngine::new(false);
    let w = window(TIP, BIT_MAINNET);
    let bits = expected_bits(TIP, BIT_MAINNET);
    let hdr = header(TIP, bits, 0xBAD);
    let ctx = ctx(&w);

    // Bad nonce in the tip window: the synchronous gate trips — the
    // header never counts toward "synced".
    let bad = FakeHasher::new(vec![0xBAD]);
    let before = bad.call_count();
    let err = engine.verify_sync(&bad, &hdr, &ctx).unwrap_err();
    assert!(
        matches!(err, PolicyError::BadPoW { height: h } if h == TIP),
        "bad PoW in the tip window must fail the synchronous gate: {err}"
    );
    assert_eq!(
        bad.call_count(),
        before + 1,
        "tip-window PoW ran exactly once"
    );

    // Good nonce in the same window: passes, classifies TipWindow.
    let good = FakeHasher::new(Vec::new());
    assert_eq!(
        engine
            .verify_sync(&good, &header(TIP, bits, 0x0), &ctx)
            .unwrap(),
        HeaderClass::TipWindow
    );
}

// --------------------------------------------------------------------------
// bad-diffbits on every header, before any GhostRider gate
// --------------------------------------------------------------------------

#[test]
fn nbits_check_runs_on_every_header_before_ghostrider() {
    let engine = PolicyEngine::new(false);
    let probe = FakeHasher::new(Vec::new()); // must never fire

    // (a) Tip window.
    let w_tip = window(TIP, BIT_MAINNET);
    let hdr = header(TIP, expected_bits(TIP, BIT_MAINNET) ^ 1, 1);
    assert!(matches!(
        engine.verify_sync(&probe, &hdr, &ctx(&w_tip)).unwrap_err(),
        PolicyError::BadNBits { height: h, .. } if h == TIP
    ));

    // (b) Post-checkpoint, outside the window.
    let w_ow = window(OUT_OF_WINDOW, BIT_MAINNET);
    let hdr2 = header(
        OUT_OF_WINDOW,
        expected_bits(OUT_OF_WINDOW, BIT_MAINNET) ^ 1,
        1,
    );
    assert!(matches!(
        engine
            .verify_sync(&probe, &hdr2, &ctx(&w_ow))
            .unwrap_err(),
        PolicyError::BadNBits { height: h, .. } if h == OUT_OF_WINDOW
    ));

    // (c) Pre-checkpoint.
    let w_pc = window(PRE_CHECKPOINT, BIT_MAINNET);
    let hdr3 = header(
        PRE_CHECKPOINT,
        expected_bits(PRE_CHECKPOINT, BIT_MAINNET) ^ 1,
        1,
    );
    assert!(matches!(
        engine
            .verify_sync(&probe, &hdr3, &ctx(&w_pc))
            .unwrap_err(),
        PolicyError::BadNBits { height: h, .. } if h == PRE_CHECKPOINT
    ));

    // In every case above the nBits check fired *before* any GhostRider
    // gate — the oracle was never invoked.
    assert_eq!(
        probe.call_count(),
        0,
        "nBits rejection must precede the GhostRider gate"
    );

    // (d) Good nBits, pre-checkpoint: the gate passes it as PreCheckpoint
    //     without any GhostRider call (full PoW is P2-A5-2's
    //     gen-checkpoint build-time job, not per-header sync work).
    let hdr4 = header(
        PRE_CHECKPOINT,
        expected_bits(PRE_CHECKPOINT, BIT_MAINNET),
        1,
    );
    assert_eq!(
        engine.verify_sync(&probe, &hdr4, &ctx(&w_pc)).unwrap(),
        HeaderClass::PreCheckpoint
    );
    assert_eq!(
        probe.call_count(),
        0,
        "pre-checkpoint gate runs no GhostRider"
    );

    // (e) Good nBits, out of window: passes as Audit — the PoW is
    //     deferred to the background pass.
    let hdr5 = header(OUT_OF_WINDOW, expected_bits(OUT_OF_WINDOW, BIT_MAINNET), 1);
    assert_eq!(
        engine.verify_sync(&probe, &hdr5, &ctx(&w_ow)).unwrap(),
        HeaderClass::Audit
    );
    assert_eq!(probe.call_count(), 0, "audit-class gate runs no GhostRider");
}

// --------------------------------------------------------------------------
// Row 3 — bad PoW outside the window: accepted at the gate, banned by
// the background pass, branch-drop flagged
// --------------------------------------------------------------------------

#[test]
fn out_of_window_bad_pow_bans_peer_and_flags_branch_drop() {
    let bits = expected_bits(OUT_OF_WINDOW, BIT_MAINNET);
    let hdr = header(OUT_OF_WINDOW, bits, 0xBAAD);
    let w = window(OUT_OF_WINDOW, BIT_MAINNET);
    let ctx = ctx(&w);

    let bad = Arc::new(FakeHasher::new(vec![0xBAAD]));
    let pool = AuditPool::with_threads(2, bad).unwrap();
    let ban = RecordingBan::default();
    let policy = PowPolicy::new(PolicyEngine::new(false), pool, Arc::new(ban.clone())).unwrap();

    // The synchronous gate accepts the header (nBits good; PoW deferred
    // — it goes to the store and the audit queue, not to "synced").
    assert_eq!(policy.verify_sync(&hdr, &ctx).unwrap(), HeaderClass::Audit);

    // Background audit: the serving peer delivered a header that fails
    // GhostRider PoW.
    let item = AuditItem {
        height: OUT_OF_WINDOW,
        header: header_bytes(&hdr).unwrap(),
        bits,
        peer: "192.0.2.7:10226".to_string(),
    };
    assert!(policy.audit(1, vec![item]));
    assert!(
        policy.wait_idle(Some(Duration::from_secs(10))),
        "audit must settle promptly"
    );

    // Failure surfaces on collect: ban fired exactly once, branch-drop
    // flagged for the driver (P2-A5) to act on.
    let outcomes = policy.collect();
    assert_eq!(outcomes.len(), 1, "one failing batch drained");
    assert_eq!(outcomes[0].id, 1);
    assert_eq!(outcomes[0].failures.len(), 1);
    assert_eq!(outcomes[0].failures[0].height, OUT_OF_WINDOW);
    assert_eq!(
        ban.calls.lock().unwrap().as_slice(),
        &[("192.0.2.7:10226".to_string(), OUT_OF_WINDOW)]
    );

    // A clean batch settles too, and now reports: P3-H2 collects every
    // settled batch (the driver counts its passed headers for the run's
    // audit summary) — still without any ban.
    let peer = "192.0.2.8:10226";
    let ok_item = AuditItem {
        height: OUT_OF_WINDOW + 1,
        header: header_bytes(&header(OUT_OF_WINDOW + 1, bits, 0x1)).unwrap(),
        bits,
        peer: peer.to_string(),
    };
    assert!(policy.audit(2, vec![ok_item]));
    assert!(policy.wait_idle(Some(Duration::from_secs(10))));
    let outcomes = policy.collect();
    assert_eq!(outcomes.len(), 1, "clean batch reports too");
    assert_eq!(outcomes[0].id, 2);
    assert!(outcomes[0].failures.is_empty());
    assert_eq!(outcomes[0].passed, 1, "the clean header is counted");
    assert!(policy.collect().is_empty(), "nothing left");
    assert_eq!(ban.calls.lock().unwrap().len(), 1, "no extra bans");
}

// --------------------------------------------------------------------------
// Pool size formula (PLAN §5.5: max(1, cores − 2) — two cores reserved for
// the synchronous path; no cap — P4-G-F5 withdrew F3's 8-thread cap)
// --------------------------------------------------------------------------

#[test]
fn pool_size_is_max_one_cores_minus_two() {
    assert_eq!(pool_size(0), 1);
    assert_eq!(pool_size(1), 1);
    assert_eq!(pool_size(2), 1);
    assert_eq!(pool_size(3), 1);
    assert_eq!(pool_size(4), 2);
    assert_eq!(pool_size(8), 6);
    assert_eq!(pool_size(10), 8);
    assert_eq!(pool_size(16), 14);
    assert_eq!(pool_size(1_000), 998);
}

// --------------------------------------------------------------------------
// Cancellation — fork drop cancels pending audits for the orphaned range
// --------------------------------------------------------------------------

#[test]
fn fork_drop_cancels_pending_audits_without_zombies() {
    let slow = Arc::new(SlowHasher::new(Duration::from_millis(120)));
    let pool = AuditPool::with_threads(2, slow.clone()).unwrap();

    // Batch 1: 30 headers in a range that will be orphaned.
    let a: Vec<AuditItem> = (5_000..5_030)
        .map(|h| AuditItem {
            height: h,
            header: header_bytes(&header(h, BIT_MAINNET, h as u32)).unwrap(),
            bits: BIT_MAINNET,
            peer: "orphan-branch".to_string(),
        })
        .collect();
    // Batch 2: 3 headers in a range that survives the reorg.
    let b: Vec<AuditItem> = (7_000..7_003)
        .map(|h| AuditItem {
            height: h,
            header: header_bytes(&header(h, BIT_MAINNET, h as u32)).unwrap(),
            bits: BIT_MAINNET,
            peer: "live-branch".to_string(),
        })
        .collect();

    assert!(pool.audit(1, a));
    assert!(pool.audit(2, b));
    std::thread::sleep(Duration::from_millis(300)); // a few items hashed

    // Reorg: the orphaned branch's range is dropped.
    let cancelled = pool.drop_range(4_900, 5_100);
    assert_eq!(cancelled, 1, "only the overlapping batch is cancelled");

    let start = Instant::now();
    assert!(
        pool.wait_idle_timeout(Some(Duration::from_secs(10))),
        "pool must not hang after a fork drop"
    );
    let settle = start.elapsed();
    assert!(
        settle < Duration::from_secs(2),
        "cancelled jobs stop at the next item boundary (settled in {settle:?})"
    );

    // No zombie results: the cancelled batch publishes nothing; the
    // surviving batch completes fully, newest first.
    let drained = pool.drain_completed();
    assert_eq!(drained.len(), 1, "no outcome from the cancelled batch");
    assert_eq!(drained[0].id, 2);
    assert_eq!(drained[0].items.len(), 3);
    assert!(
        drained[0]
            .items
            .iter()
            .all(|it| it.result == ItemResult::Ok),
        "surviving batch fully verified"
    );

    // The cancelled batch stopped hashing early and never re-published.
    let order = slow.order.lock().unwrap();
    let a_hashes = order.iter().filter(|h| **h >= 5_000 && **h < 5_030).count();
    assert!(
        a_hashes < 30,
        "cancelled batch stopped hashing ({a_hashes}/30 completed)"
    );
    let b_order: Vec<u32> = order
        .iter()
        .copied()
        .filter(|h| *h >= 7_000 && *h <= 7_002)
        .collect();
    assert_eq!(b_order, vec![7_002, 7_001, 7_000], "newest-first order");
}

// --------------------------------------------------------------------------
// Newest-first ordering (single pool thread → deterministic)
// --------------------------------------------------------------------------

#[test]
fn audit_verifies_newest_first() {
    let rec = Arc::new(SlowHasher::new(Duration::from_millis(5)));
    let pool = AuditPool::with_threads(1, rec.clone()).unwrap();
    let items: Vec<AuditItem> = [10u64, 30, 20]
        .into_iter()
        .map(|h| AuditItem {
            height: h,
            header: header_bytes(&header(h, BIT_MAINNET, h as u32)).unwrap(),
            bits: BIT_MAINNET,
            peer: "x".to_string(),
        })
        .collect();
    assert!(pool.audit(1, items));
    assert!(pool.wait_idle_timeout(Some(Duration::from_secs(10))));
    assert_eq!(*rec.order.lock().unwrap(), vec![30, 20, 10]);
}

// --------------------------------------------------------------------------
// Paranoid mode — flips pre-checkpoint coverage to the background pass
// --------------------------------------------------------------------------

#[test]
fn paranoid_flips_pre_checkpoint_coverage() {
    let bits = expected_bits(PRE_CHECKPOINT, BIT_MAINNET);
    let hdr = header(PRE_CHECKPOINT, bits, 0x7);
    let w = window(PRE_CHECKPOINT, BIT_MAINNET);
    let ctx = ctx(&w);

    // Default (paranoid off): the gate enforces nBits only — PreCheckpoint
    // — and the background pass does not cover it.
    let normal = PolicyEngine::new(false);
    let probe = FakeHasher::new(Vec::new());
    assert_eq!(
        normal.verify_sync(&probe, &hdr, &ctx).unwrap(),
        HeaderClass::PreCheckpoint
    );
    assert_eq!(probe.call_count(), 0);

    // Paranoid on: the same header classifies Audit — the background pass
    // covers pre-checkpoint headers too. The gate itself still does not
    // run GhostRider (row 2 only).
    let paranoid = PolicyEngine::new(true);
    assert!(paranoid.is_paranoid());
    assert_eq!(
        paranoid.verify_sync(&probe, &hdr, &ctx).unwrap(),
        HeaderClass::Audit
    );
    assert_eq!(
        probe.call_count(),
        0,
        "the gate never runs GhostRider for pre-checkpoint headers; the background pass does"
    );

    // …and the background pass really does run the full PoW on it.
    let probe_clone = probe.clone();
    let pool = AuditPool::with_threads(1, Arc::new(probe)).unwrap();
    assert!(pool.audit(
        9,
        vec![AuditItem {
            height: PRE_CHECKPOINT,
            header: header_bytes(&hdr).unwrap(),
            bits,
            peer: "p".to_string(),
        }]
    ));
    assert!(pool.wait_idle_timeout(Some(Duration::from_secs(10))));
    assert_eq!(
        probe_clone.call_count(),
        1,
        "paranoid: pre-checkpoint header fully PoW-verified in the background"
    );
    let drained = pool.drain_completed();
    assert_eq!(drained.len(), 1);
    assert_eq!(drained[0].items[0].result, ItemResult::Ok);
}

// --------------------------------------------------------------------------
// Seam honesty — the real `pow_hash` against Core-computed vectors
// --------------------------------------------------------------------------

fn vector_file(rel: &str) -> serde_json::Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(rel);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    serde_json::from_str(&text).unwrap()
}

fn must<T>(v: Option<T>, what: &str) -> T {
    match v {
        Some(v) => v,
        None => panic!("vector field missing: {what}"),
    }
}

fn from_hex(s: &str) -> Vec<u8> {
    let s = s.trim_start_matches("0x");
    assert_eq!(s.len() % 2, 0, "odd-length hex: {s:?}");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

/// Seam-honesty smoke test (card P2-A4): the fake shims above prove the
/// policy wiring; this proves the seam itself is honest by running the
/// **real** GhostRider `pow_hash` through [`PowHasher`] on three real
/// mainnet headers (first, middle, tip of the Core vector set) and
/// comparing byte-for-byte with the hashes Core's own
/// `contrib/ghostrider-py` binding computed (develop @ 458a069). A
/// byte-order mistake in the seam (stored vs display order — ADR-0002)
/// fails here.
#[test]
fn smoke_real_pow_hash_matches_core_vectors() {
    let v = vector_file("tools/vectors/ghostrider/mainnet_gr.json");
    let entries = must(v["vectors"].as_array(), "vectors array");
    assert!(
        entries.len() >= 2_000,
        "expected the full mainnet vector set, got {}",
        entries.len()
    );
    let last = entries.len() - 1;
    for i in [0usize, entries.len() / 2, last] {
        let e = &entries[i];
        let height = must(e["height"].as_u64(), "height");
        let header: [u8; 80] = from_hex(must(e["header"].as_str(), "header"))
            .as_slice()
            .try_into()
            .unwrap();
        let expected: [u8; 32] = from_hex(must(e["gr_hash"].as_str(), "gr_hash"))
            .as_slice()
            .try_into()
            .unwrap();
        let bits = u32::from_str_radix(must(e["bits"].as_str(), "bits"), 16).unwrap();

        let real = RealHasher;
        let got = real.pow_hash(&header);
        assert_eq!(
            got, expected,
            "seam must produce exactly Core's stored-order GhostRider hash (height {height})"
        );
        assert!(
            pow_within_target(&got, bits),
            "real mainnet header must satisfy its PoW target (height {height})"
        );
    }
}

// --------------------------------------------------------------------------
// P2-A4-F — the batch gate: tip-window PoW on up to 8 threads (ADR-0002)
// --------------------------------------------------------------------------

/// Sequential reference gate: per-header `verify_sync` in batch order —
/// the pre-P2-A4-F driver behaviour, the correctness oracle for the
/// parallel batch.
fn sequential_gate(
    policy: &PowPolicy,
    items: &[SyncBatchItem],
) -> Result<Vec<HeaderClass>, PolicyError> {
    let mut classes = Vec::with_capacity(items.len());
    for item in items {
        classes.push(policy.verify_sync(item.header, &item.ctx)?);
    }
    Ok(classes)
}

/// A run of consecutive headers ending at `TIP` (oldest first); every
/// header carries its own good nBits unless `bad_bits_at` flips one, and
/// the nonce list decides which headers the fake hasher fails.
struct HeaderRun {
    /// The headers in batch order (index 0 = `TIP − count + 1`).
    headers: Vec<BlockHeader>,
    /// Each header's difficulty window (the 61 headers before it).
    priors: Vec<Vec<HeaderMeta>>,
}

impl HeaderRun {
    /// `count` consecutive headers ending at `TIP`. Heights ≤ `TIP −
    /// TIP_WINDOW` classify Audit; the rest TipWindow.
    fn new(count: u64, nonces: &[u32], bad_bits_at: Option<usize>) -> Self {
        assert_eq!(nonces.len(), count as usize);
        let start = TIP - count + 1;
        let mut headers = Vec::with_capacity(count as usize);
        let mut priors = Vec::with_capacity(count as usize);
        for (i, h) in (start..=TIP).enumerate() {
            let good = expected_bits(h, BIT_MAINNET);
            let bits = if Some(i) == bad_bits_at {
                good ^ 0x01 // fail bad-diffbits exactly here
            } else {
                good
            };
            headers.push(header(h, bits, nonces[i]));
            priors.push(window(h, BIT_MAINNET));
        }
        Self { headers, priors }
    }

    /// The batch items, borrowing the run's headers and windows.
    fn items<'a>(&'a self) -> Vec<SyncBatchItem<'a>> {
        self.headers
            .iter()
            .zip(self.priors.iter())
            .map(|(h, p)| SyncBatchItem {
                header: h,
                ctx: ctx(p),
            })
            .collect()
    }
}

fn policy_with(bad_nonces: Vec<u32>) -> PowPolicy {
    let bad = FakeHasher::new(bad_nonces);
    let pool = AuditPool::with_threads(2, Arc::new(bad)).unwrap();
    PowPolicy::with_tip_threads(
        PolicyEngine::new(false),
        pool,
        Arc::new(RecordingBan::default()),
        4,
    )
    .expect("tip pool builds")
}

/// Parallel and sequential gates give identical outcomes — same classes,
/// same error, same lowest failing height — across the failure shapes:
/// one bad PoW, two (lowest wins), an nBits failure, and an nBits failure
/// *higher* than a PoW failure (the PoW at the lower height still reports
/// first, exactly as the sequential gate does).
#[test]
fn batch_gate_matches_sequential_including_bad_headers() {
    let cases: [(&str, Vec<u32>, Option<usize>); 5] = [
        ("clean run", vec![], None),
        ("one bad PoW", vec![0xBAD1], None),
        (
            "two bad PoWs: lowest height wins",
            vec![0xBAD1, 0xBAD2],
            None,
        ),
        ("nBits failure precedes its own PoW", vec![0xBAD1], Some(5)),
        (
            "lower PoW failure reports before a higher nBits failure",
            vec![0xBAD1],
            Some(15),
        ),
    ];
    for (name, bad_nonces, bad_bits_at) in cases {
        // Nonces 0..N, with the bad ones where the case names them.
        let count = 32u64;
        let mut nonces = (0..count).map(|i| i as u32).collect::<Vec<_>>();
        if let Some(n) = bad_nonces.first() {
            nonces[10] = *n;
        }
        if let Some(n) = bad_nonces.get(1) {
            nonces[20] = *n;
        }
        let run = HeaderRun::new(count, &nonces, bad_bits_at);
        let items = run.items();
        let policy = policy_with(bad_nonces.clone());

        let seq = sequential_gate(&policy, &items);
        let par = policy.verify_batch_sync(&items);
        assert_eq!(par, seq, "{name}: parallel and sequential gates agree");

        match &par {
            Err(PolicyError::BadPoW { height }) => {
                assert!(
                    *height > TIP - count,
                    "{name}: failing header is inside the run"
                );
            }
            Err(PolicyError::BadNBits { height, .. }) => {
                assert!(
                    *height == TIP - count + 1 + bad_bits_at.expect("case has an index") as u64
                );
            }
            // P6-F010: the run's synthetic headers carry strictly rising
            // past times (height * 120), so neither timestamp rule can
            // fire in these cases — the arms pin that.
            Err(PolicyError::TimeTooOld { .. }) | Err(PolicyError::TimeTooNew { .. }) => {
                panic!("{name}: the run's past monotonic times cannot trip a timestamp rule")
            }
            Err(PolicyError::Serialize(_)) => panic!("{name}: serialization cannot fail here"),
            Ok(classes) => assert!(classes.iter().all(|c| *c == HeaderClass::TipWindow)),
        }
    }
}

/// The batch gate hashes only tip-window headers: audit-class headers
/// pass the gate (nBits only) and are left to the background pool — the
/// sequential gate makes the same call.
#[test]
fn batch_gate_hashes_only_tip_window_headers() {
    // 722 consecutive headers: the two oldest (≤ TIP − 720) classify
    // Audit; the remaining 720 sit inside the window.
    let count = 722u64;
    let nonces = (0..count).map(|i| i as u32).collect::<Vec<_>>();
    let run = HeaderRun::new(count, &nonces, None);
    let items = run.items();

    let bad = FakeHasher::new(vec![]);
    let pool = AuditPool::with_threads(2, Arc::new(bad.clone())).unwrap();
    let policy = PowPolicy::with_tip_threads(
        PolicyEngine::new(false),
        pool,
        Arc::new(RecordingBan::default()),
        4,
    )
    .expect("tip pool builds");

    let classes = policy
        .verify_batch_sync(&items)
        .expect("mixed batch passes");
    let tip_count = classes
        .iter()
        .filter(|c| **c == HeaderClass::TipWindow)
        .count();
    let audit_count = classes.iter().filter(|c| **c == HeaderClass::Audit).count();
    assert_eq!(tip_count, (count as usize) - 2, "window math");
    assert_eq!(audit_count, 2, "the two oldest headers are Audit class");
    assert_eq!(
        bad.call_count(),
        tip_count,
        "only tip-window headers run the synchronous PoW"
    );

    // The sequential gate makes the identical classification decision.
    let seq = sequential_gate(&policy, &items).expect("sequential gate passes");
    assert_eq!(seq, classes);
}

/// Timing (sleep-based, so CPU load can't make it flaky): the 720-header
/// tip window on 4 threads finishes well under the ADR-0002 budget —
/// under 0.6× the sequential time. 10 ms/hash scales the ADR's measured
/// 30 ms/hash (≈ 24 s single-thread, ≈ 5–8 s on four).
#[test]
fn batch_gate_beats_sequential_on_the_720_header_window() {
    let count = 720u64;
    let nonces = (0..count).map(|i| i as u32).collect::<Vec<_>>();
    let run = HeaderRun::new(count, &nonces, None);
    let items = run.items();
    let slow = SlowHasher::new(Duration::from_millis(10));
    let pool = AuditPool::with_threads(2, Arc::new(slow)).unwrap();
    let policy = PowPolicy::with_tip_threads(
        PolicyEngine::new(false),
        pool,
        Arc::new(RecordingBan::default()),
        4,
    )
    .expect("tip pool builds");

    // Sequential: 720 × 10 ms ≈ 7.2 s (the pre-P2-A4-F cost shape).
    let t0 = Instant::now();
    let seq = sequential_gate(&policy, &items).expect("sequential gate passes");
    let seq_time = t0.elapsed();

    // Parallel: the ADR-0002 budget (≈ 1.8 s here at 10 ms / 4 threads).
    let t0 = Instant::now();
    let par = policy
        .verify_batch_sync(&items)
        .expect("parallel gate passes");
    let par_time = t0.elapsed();

    assert_eq!(par, seq, "outcomes must not change with the thread count");
    assert!(par.iter().all(|c| *c == HeaderClass::TipWindow));
    assert!(
        par_time < seq_time * 3 / 5,
        "4-thread batch gate ({par_time:?}) must finish under 0.6× the sequential time ({seq_time:?})"
    );
}

/// The gate pool sizing formula: half of the threads, four to eight, never
/// more than there are — the wallet stays light (ADR-0002).
#[test]
fn tip_window_pool_takes_half_of_the_threads_up_to_eight() {
    for (threads, want) in [
        (0, 1),
        (1, 1),
        (2, 2),
        (4, 4),
        (6, 4),
        (8, 4),
        (12, 6),
        (16, 8),
        (32, 8),
    ] {
        assert_eq!(tip_threads_for(threads), want, "{threads} threads");
    }
    assert!((1..=8).contains(&tip_window_threads()));
}

// --------------------------------------------------------------------------
// P3-H3 — honest `pow_verified_through`, kept across runs (Fable F15
// part 2)
// --------------------------------------------------------------------------

/// P3-H3 rig params: the fixture chain sits far below MAINNET's newest
/// embedded checkpoint, so override it to `newest_cp` (a header at or
/// below it is pre-checkpoint — the checkpoint table's job, never
/// audited).
fn h3_params(newest_cp: u64) -> NetworkParams {
    NetworkParams {
        newest_checkpoint_height: newest_cp,
        ..P
    }
}

/// MAINNET's powLimit compact (the fixture's difficulty floor).
const H3_POW_LIMIT: u32 = 0x2000_ffff;

/// Fixture chain `base..=tip` with per-height nBits the A3 engine expects
/// (the difficulty window never reaches before `base` — the sync_segments
/// P3-H2 pattern).
fn h3_chain(base: u64, tip: u64) -> Vec<BlockHeader> {
    let mut headers = Vec::with_capacity((tip - base + 1) as usize);
    let mut metas: Vec<HeaderMeta> = Vec::new();
    let mut prev = BlockHash::ZERO;
    for h in base..=tip {
        // `metas` is positional (index `x − base` holds height `x`); the
        // difficulty window is the up-to-61 stored headers before `h`.
        let start = ((h - base) as usize).saturating_sub(61);
        let bits = if h <= base {
            H3_POW_LIMIT
        } else {
            next_work_required(&metas[start..(h - base) as usize], &PowParams::MAINNET).0
        };
        let time = 1_700_000_000 + h as u32 * 10;
        let hdr = BlockHeader {
            version: 0x04,
            prev_block: prev,
            merkle_root: BlockHash::ZERO,
            time,
            bits,
            nonce: h as u32,
        };
        prev = hdr.hash();
        headers.push(hdr);
        metas.push(HeaderMeta {
            height: h,
            time,
            bits,
        });
    }
    headers
}

/// One checkpoint row from a fixture header.
fn h3_cp(height: u64, header: &BlockHeader) -> Checkpoint {
    Checkpoint {
        height,
        hash: header.hash(),
        nbits: H3_POW_LIMIT,
        time: header.time,
        chainwork: U256::from_limbs([0; 4]),
        merkle_root: header.hash(),
    }
}

/// Synthetic table: the base row (`SyncMode::Base` requires it) plus the
/// five Core rows `CheckpointTable::load` demands.
fn h3_cps(chain: &[BlockHeader], base: u64) -> CheckpointTable {
    let mut entries = vec![h3_cp(base, &chain[0])];
    entries.extend_from_slice(CORE_CPS);
    entries.sort_by_key(|c| c.height);
    CheckpointTable::load(&entries).expect("synthetic checkpoint table loads")
}

/// Serves a fixed chain: `getheaders` returns `start_height..=(start + max
/// − 1)` clipped to the chain (empty past its tip); `getblock` serves by
/// hash.
#[derive(Clone)]
struct H3Fetcher {
    /// Store base height of `chain[0]` (the vector is positional).
    base: u64,
    chain: Arc<Vec<BlockHeader>>,
}

impl SegmentFetcher for H3Fetcher {
    fn fetch_headers<'a>(
        &'a self,
        _endpoint: &'a Endpoint,
        _locator: BlockHash,
        start_height: u64,
        max: usize,
        _stop: BlockHash,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<BlockHeader>, SyncError>> + Send + 'a>>
    where
        Self: 'a,
    {
        let base = self.base;
        let chain = Arc::clone(&self.chain);
        Box::pin(async move {
            let tip_h = base + chain.len() as u64 - 1;
            let last = start_height
                .saturating_add(max as u64)
                .saturating_sub(1)
                .min(tip_h);
            if start_height > last {
                return Ok(Vec::new());
            }
            Ok(chain[(start_height - base) as usize..=(last - base) as usize].to_vec())
        })
    }

    fn fetch_block_header<'a>(
        &'a self,
        _endpoint: &'a Endpoint,
        hash: BlockHash,
    ) -> Pin<Box<dyn Future<Output = Result<BlockHeader, SyncError>> + Send + 'a>>
    where
        Self: 'a,
    {
        let chain = Arc::clone(&self.chain);
        Box::pin(async move {
            chain
                .iter()
                .find(|h| h.hash() == hash)
                .copied()
                .ok_or_else(|| SyncError::FetchBlock {
                    hash: format!("{hash}"),
                    reason: "stub chain has no such header".to_string(),
                })
        })
    }
}

/// Passes every PoW (zero hash ≤ any target) until the process-wide call
/// count reaches `threshold`, then parks the calling thread forever —
/// models an audit drain that runs out of time (P3-H3). The synchronous
/// gate hashes exactly the tip-window count before any audit is enqueued,
/// so `threshold = tip-window count` lets the whole gate through and hangs
/// every audit (the parked pool dies with the test process).
#[derive(Clone)]
struct HangAfter {
    threshold: usize,
    count: Arc<AtomicUsize>,
}

impl HangAfter {
    fn new(threshold: usize) -> Self {
        Self {
            threshold,
            count: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl PowHasher for HangAfter {
    fn pow_hash(&self, _header: &[u8; 80]) -> [u8; 32] {
        if self.count.fetch_add(1, Ordering::SeqCst) >= self.threshold {
            loop {
                // No unparker exists: the thread sleeps forever.
                std::thread::park();
            }
        }
        [0u8; 32]
    }
}

/// Passes every PoW (zero hash ≤ any target) — the catch-up runs' fast
/// auditor.
struct ZeroHasher;

impl PowHasher for ZeroHasher {
    fn pow_hash(&self, _header: &[u8; 80]) -> [u8; 32] {
        [0u8; 32]
    }
}

/// P4-G-F2 / P4F-18: passes every hash instantly except `fail_nonce`,
/// which sleeps `delay` — well past the run's bounded drain cap (the
/// production wait, since P4F-18) — and then fails PoW: a background
/// audit whose outcome lands after `run` returned.
struct LateFailHasher {
    fail_nonce: u32,
    delay: Duration,
}

impl LateFailHasher {
    fn new(fail_nonce: u32) -> Self {
        Self {
            fail_nonce,
            delay: Duration::from_secs(5),
        }
    }
}

impl PowHasher for LateFailHasher {
    fn pow_hash(&self, header: &[u8; 80]) -> [u8; 32] {
        let nonce = u32::from_le_bytes(header[76..80].try_into().unwrap());
        if nonce == self.fail_nonce {
            std::thread::sleep(self.delay);
            [0xff; 32] // max u256 > any target ⇒ BadPoW
        } else {
            [0x00; 32]
        }
    }
}

const H3_PEERS: [&str; 3] = ["10.1.0.1:10226", "10.2.0.1:10226", "10.3.0.1:10226"];

fn h3_endpoints() -> Vec<Endpoint> {
    H3_PEERS
        .iter()
        .map(|p| Endpoint::parse(p).unwrap())
        .collect()
}

/// Three peers all announcing `tip` (tip agreement: 3 on 3 /16s → synced).
fn h3_tips(tip: u64) -> Vec<PeerTip> {
    H3_PEERS
        .iter()
        .map(|p| PeerTip {
            endpoint: Endpoint::parse(p).unwrap(),
            height: tip,
        })
        .collect()
}

fn h3_tmp_dir(tag: &str) -> std::path::PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let p = std::env::temp_dir().join(format!(
        "rl-spv-pow-policy-{}-{}-{tag}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// One driver pass against the stub peers in `dir`. `hasher` is the audit
/// pool's hasher (`HangAfter` times the drain out; `ZeroHasher` catches
/// up); `drain_floor` is the drain-wait test seam (P4-G-F2): `Some` waits
/// up to it (early exit on idle) and overrides the production cap; `None`
/// is production — a bounded wait (the driver's `AUDIT_DRAIN_CAP`, P4F-18),
/// then collect whatever settled. A non-empty store resumes from its stored
/// tip.
fn h3_run(
    newest_cp: u64,
    base: u64,
    tip: u64,
    dir: &std::path::Path,
    hasher: Arc<dyn PowHasher>,
    drain_floor: Option<Duration>,
) -> rl_spv::sync::SyncReport {
    let chain = Arc::new(h3_chain(base, tip));
    let table = h3_cps(&chain, base);
    let pool = AuditPool::with_threads(2, hasher).expect("audit pool builds");
    let policy = PowPolicy::new(
        PolicyEngine::new(false),
        pool,
        Arc::new(RecordingBan::default()),
    )
    .unwrap();
    h3_run_with(
        h3_params(newest_cp),
        base,
        tip,
        dir,
        policy,
        &chain,
        &table,
        drain_floor,
    )
}

/// [`h3_run`] with explicit `params` and an externally built `policy`: its
/// audit pool may be shared across passes (the pool outlives `run_inner` —
/// P3-H3-F1's same-pool test).
#[allow(clippy::too_many_arguments)] // test harness seam: one arg per pass input
fn h3_run_with(
    params: NetworkParams,
    base: u64,
    tip: u64,
    dir: &std::path::Path,
    policy: PowPolicy,
    chain: &Arc<Vec<BlockHeader>>,
    table: &CheckpointTable,
    drain_floor: Option<Duration>,
) -> rl_spv::sync::SyncReport {
    let mut store = Store::open_cold(dir, base).unwrap();
    let resume = if store.dat.is_empty() {
        None
    } else {
        store.dat.tip_height()
    };
    let fetcher = H3Fetcher {
        base,
        chain: Arc::clone(chain),
    };
    let genesis = chain[0].hash();
    let mut driver = SyncDriver::with_fetcher(params, policy, fetcher, genesis);
    if let Some(floor) = drain_floor {
        driver = driver.with_drain_floor(floor);
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(driver.run(
            &mut store,
            &h3_endpoints(),
            &h3_tips(tip),
            &RunRequest {
                cps_override: Some(table),
                mode: SyncMode::Base(base),
                resume_from: resume,
                deadline: None,
            },
        ))
        .expect("h3 sync run succeeds")
}

/// A drain that runs out of time leaves the mark below the lowest
/// unfinished audit (Fable F15 part 2): `pow_verified_through` must not
/// claim headers whose background PoW never finished.
#[test]
fn timed_out_drain_leaves_mark_below_unfinished() {
    const TIP: u64 = 1000;
    // Tip window (TIP − 720, TIP]: 721..=1000 → the gate hashes exactly
    // 720 headers; every fetched header at or below 280 is Audit class
    // (280 of them — the base record at 0 is never audited).
    let dir = h3_tmp_dir("timeout");
    let report = h3_run(
        0,
        0,
        TIP,
        &dir,
        Arc::new(HangAfter::new(720)),
        Some(Duration::from_millis(250)),
    );
    assert_eq!(
        report.audit.queued, 280,
        "every out-of-window header queued"
    );
    assert!(
        report.audit.unfinished > 0,
        "the 250 ms floor ran out while audits were still queued ({} passed)",
        report.audit.passed
    );
    let lowest = report
        .audit
        .lowest_unfinished
        .expect("unfinished has a lowest height");
    assert!(
        report.pow_audited_through < lowest,
        "mark {} must sit below the lowest unfinished audit {lowest}",
        report.pow_audited_through
    );
}

/// The mark survives the process: the next run re-audits the stored
/// headers above it and the mark reaches the tip (Fable F15 part 2).
/// Run 3 — a caught-up pass — requeues nothing: that only happens if
/// run 2's mark actually persisted to the store's meta.
#[test]
fn next_run_reaudits_and_mark_reaches_tip() {
    const TIP: u64 = 1000;
    let dir = h3_tmp_dir("resume");
    // Run 1: the drain times out — the mark sits below the unfinished
    // prefix (see timed_out_drain_leaves_mark_below_unfinished).
    let r1 = h3_run(
        0,
        0,
        TIP,
        &dir,
        Arc::new(HangAfter::new(720)),
        Some(Duration::from_millis(250)),
    );
    assert!(
        r1.audit.unfinished > 0,
        "run 1's drain left audits unfinished"
    );
    let mark1 = r1.pow_audited_through;
    // Run 2: a fresh pool (the previous one is hung) re-audits the stored
    // headers above the persisted mark and verifies them all.
    let r2 = h3_run(
        0,
        0,
        TIP,
        &dir,
        Arc::new(ZeroHasher),
        Some(Duration::from_millis(250)),
    );
    assert_eq!(
        r2.audit.queued,
        TIP - mark1,
        "run 2 requeues exactly the stored headers above the persisted mark \
         up to the pre-download tip — a prior run's window is re-audited, not \
         trusted (P4F-19)"
    );
    assert_eq!(
        r2.audit.unfinished, 0,
        "the catch-up drain settles everything"
    );
    assert_eq!(
        r2.pow_audited_through, TIP,
        "the mark reaches the tip once the gap is audited"
    );
    // Run 3: caught up, nothing to requeue — the persisted mark held.
    let r3 = h3_run(
        0,
        0,
        TIP,
        &dir,
        Arc::new(ZeroHasher),
        Some(Duration::from_millis(250)),
    );
    assert_eq!(
        r3.audit.queued, 0,
        "no stored header sits above the persisted mark"
    );
    assert_eq!(r3.pow_audited_through, TIP);
}

/// A store with a non-zero base (the mainnet birthday path that bit
/// P3-G-F1): the mark never drops below the base, and the requeue spans
/// (base, tip].
#[test]
fn nonzero_base_store_audit_mark_works() {
    const TIP: u64 = 1100;
    const BASE: u64 = 100;
    let dir = h3_tmp_dir("nonzero-base");
    // Tip window (TIP − 720, TIP]: 381..=1100 → the gate hashes exactly
    // 720; 101..=380 is Audit class (280 of them).
    let r1 = h3_run(
        0,
        BASE,
        TIP,
        &dir,
        Arc::new(HangAfter::new(720)),
        Some(Duration::from_millis(250)),
    );
    assert_eq!(r1.audit.queued, 280, "every out-of-window header queued");
    assert!(
        r1.audit.unfinished > 0,
        "the floor ran out while audits were queued"
    );
    assert!(
        r1.pow_audited_through >= BASE,
        "mark {} must never drop below the store base {BASE}",
        r1.pow_audited_through
    );
    let lowest = r1
        .audit
        .lowest_unfinished
        .expect("unfinished has a lowest height");
    assert!(
        r1.pow_audited_through < lowest,
        "mark {} must sit below the lowest unfinished audit {lowest}",
        r1.pow_audited_through
    );
    let r2 = h3_run(
        0,
        BASE,
        TIP,
        &dir,
        Arc::new(ZeroHasher),
        Some(Duration::from_millis(250)),
    );
    assert_eq!(
        r2.audit.queued,
        TIP - BASE,
        "requeue spans (base, tip] — the mark sat at the base; a prior run's \
         window is re-audited, not trusted (P4F-19)"
    );
    assert_eq!(r2.pow_audited_through, TIP);
}

/// P3-H3-R note 2 (P3-H3-F1): step 3b requeued stored headers with fresh
/// batch ids even when the pool still held them from a previous pass whose
/// drain timed out — the pool dedups by batch id only, so the same heights
/// would be audited twice and the drain deadline would stretch. The
/// The requeue now skips heights the pool still holds: a timed-out drain
/// followed by a second pass on the same pool queues each height once.
/// (P4F-19: the prior pass's window heights are re-audited once — the
/// shared pool's live tail is still skipped.)
#[test]
fn same_pool_second_pass_queues_each_height_once() {
    const TIP: u64 = 1000;
    // The tip window shrinks to 4 headers: pass 2's requeue (and the
    // 50 ms/item drain cap) then covers just the 4 window heights, while
    // pass 1's timed-out drain leaves the 996 audit-class headers live in
    // the shared pool — the window size does not change the behaviour.
    let params = NetworkParams {
        newest_checkpoint_height: 0,
        tip_window: 4,
        ..P
    };
    let dir = h3_tmp_dir("same-pool");
    let chain = Arc::new(h3_chain(0, TIP));
    let table = h3_cps(&chain, 0);
    // Pass 1's pool hangs every audit after the 4-header gate (HangAfter's
    // threshold = the gate's hash count), so its drain times out with all
    // 996 audit-class headers still live; pass 2 reuses the same pool.
    let pool = AuditPool::with_threads(2, Arc::new(HangAfter::new(4))).expect("audit pool builds");
    let policy = PowPolicy::new(
        PolicyEngine::new(false),
        pool,
        Arc::new(RecordingBan::default()),
    )
    .unwrap();
    let r1 = h3_run_with(
        params,
        0,
        TIP,
        &dir,
        policy.clone(),
        &chain,
        &table,
        Some(Duration::from_millis(250)),
    );
    assert_eq!(
        r1.audit.queued,
        TIP - 4,
        "every out-of-window header queued"
    );
    assert!(
        r1.audit.unfinished > 0,
        "the 250 ms floor ran out while audits were still queued ({} passed)",
        r1.audit.passed
    );
    assert_eq!(
        r1.pow_audited_through, 0,
        "the mark sits below the lowest unfinished audit"
    );
    // Pass 2 on the same pool: the 996 heights are still live there, so
    // step 3b requeues only the 4 window heights — each height is queued
    // exactly once across both passes.
    let r2 = h3_run_with(
        params,
        0,
        TIP,
        &dir,
        policy.clone(),
        &chain,
        &table,
        Some(Duration::from_millis(250)),
    );
    assert_eq!(
        r2.audit.queued, 4,
        "heights still live in the pool are not requeued — new items plus \
         the 4 window heights of the prior pass, which no gate of this \
         shared-pool shape has settled (re-audited once — P4F-19)"
    );
    assert_eq!(
        r1.audit.queued,
        TIP - 4,
        "each stored audit-class height queued exactly once across both passes"
    );
    assert!(
        r2.audit.unfinished > 0,
        "the hung pool still holds pass 1's audits ({} passed)",
        r2.audit.passed
    );
}

/// P4-G-F2 / P4F-18: run 1 (production shape — the bounded drain cap, no
/// test floor) returns `synced` while the background audits are still in
/// flight; a slow audit then fails **after** the run returned (past the
/// cap), and run 2 (the steady round, same pool) collects it: the failure
/// rolls the store back below the failed height and bans the serving peer
/// (A5-1-ER F3, P3-H2).
#[test]
fn late_audit_failure_collected_after_the_run_rolls_back() {
    const TIP: u64 = 1000;
    // Tip window (TIP − 4, TIP]: 997..=1000 → the gate hashes 4 headers;
    // 1..=996 is Audit class (996 of them — the base record at 0 is never
    // audited). The failing nonce sits deep in the audit class.
    const FAIL_NONCE: u64 = 500;
    let params = NetworkParams {
        newest_checkpoint_height: 0,
        tip_window: 4,
        ..P
    };
    let dir = h3_tmp_dir("late-fail");
    let chain = Arc::new(h3_chain(0, TIP));
    let table = h3_cps(&chain, 0);
    let pool = AuditPool::with_threads(2, Arc::new(LateFailHasher::new(FAIL_NONCE as u32)))
        .expect("audit pool builds");
    let bans = Arc::new(RecordingBan::default());
    let policy = PowPolicy::new(PolicyEngine::new(false), pool, bans.clone()).unwrap();
    // Run 1 — production shape (no drain floor; the bounded 4 s cap
    // applies): the tip window verifies and the run returns; the 996
    // audits are still hashing in the pool (the slow one sleeps past the
    // cap, so it settles after this return).
    let r1 = h3_run_with(params, 0, TIP, &dir, policy.clone(), &chain, &table, None);
    assert!(r1.decision.synced, "synced waits for the tip window only");
    assert_eq!(
        r1.audit.queued,
        TIP - 4,
        "every out-of-window header queued"
    );
    assert!(
        r1.audit.unfinished > 0,
        "audits still in flight at run 1's return ({} passed)",
        r1.audit.passed
    );
    assert_eq!(
        r1.audit.failed, 0,
        "the slow failure has not settled by run 1's collect"
    );
    // Let the slow hash settle: the pool completes the failing batch while
    // the run is not waiting on it.
    std::thread::sleep(Duration::from_secs(2));
    // Run 2 — the steady round collects what settled, including the
    // failure: rollback + ban, not synced.
    let r2 = h3_run_with(params, 0, TIP, &dir, policy.clone(), &chain, &table, None);
    assert_eq!(
        r2.audit.failed, 1,
        "the late failure is collected in run 2 ({} passed)",
        r2.audit.passed
    );
    assert!(
        !r2.decision.synced,
        "the rollback drops the tip below the agreed target — not synced"
    );
    assert!(
        bans.calls
            .lock()
            .unwrap()
            .iter()
            .any(|(_, h)| *h == FAIL_NONCE),
        "the serving peer of the failed header is banned"
    );
    let store = Store::open(&dir).unwrap();
    assert_eq!(
        store.dat.tip_height().unwrap(),
        FAIL_NONCE - 1,
        "the branch is dropped below the failed height"
    );
}

// ---------------------------------------------------------------------------
// P6-F010-F1 — the header-extension core (extend_headers) applies Core's
// time rules exactly as the synchronous gate does, and a time-too-new
// refusal never bans: a peer with a slow local clock (a dual-boot
// timezone mix-up) must stay usable after its tip-window header is
// refused as "from the future" (Core's `state.Invalid(false)`, DoS 0).

/// Fixture anchor (the mainnet newest checkpoint — the extension
/// target) and the span extended above it.
const TNN_BASE: u64 = 1_352_257;
/// 70 headers above the anchor: the last one sits at `TNN_BASE + 70`,
/// ABOVE the cold-start incomplete-window zone (`a + 61`) where gate
/// failures are never banned, so the ban assertions below are decisive
/// (pre-F1, the same failure banned through the generic Gate height).
const TNN_SPAN: u64 = 70;

/// The fixture chain: 71 headers from `TNN_BASE` with strictly rising
/// past times (each header beats the median of its predecessors) and
/// bits computed exactly as the gate sees them — powLimit while the
/// difficulty window is incomplete, the DGW value once 61 records
/// exist. Only the last header's time is set by the caller (the
/// time-too-new subject).
fn tnn_chain(last_time: u32) -> Vec<BlockHeader> {
    let mut metas: Vec<HeaderMeta> = Vec::new();
    let mut headers = Vec::with_capacity(TNN_SPAN as usize + 1);
    let mut prev = BlockHash::ZERO;
    for i in 0..=TNN_SPAN {
        let h = TNN_BASE + i;
        let bits = next_work_required(&metas, &PowParams::MAINNET).0;
        let time = if i == TNN_SPAN {
            last_time
        } else {
            1_700_000_000 + (i * 120) as u32
        };
        let hdr = BlockHeader {
            version: 0x04,
            prev_block: prev,
            merkle_root: BlockHash::ZERO,
            time,
            bits,
            nonce: h as u32,
        };
        prev = hdr.hash();
        metas.push(HeaderMeta {
            height: h,
            time,
            bits,
        });
        headers.push(hdr);
    }
    headers
}

/// Serves the fixture chain to whichever peer asks (every peer serves
/// the same data — the test is about the ban decision, not rotation).
#[derive(Clone)]
struct TnnFetcher {
    chain: Arc<Vec<BlockHeader>>,
}

impl SegmentFetcher for TnnFetcher {
    fn fetch_headers<'a>(
        &'a self,
        _endpoint: &'a Endpoint,
        _locator: BlockHash,
        start_height: u64,
        max: usize,
        _stop: BlockHash,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<BlockHeader>, SyncError>> + Send + 'a>>
    where
        Self: 'a,
    {
        let chain = Arc::clone(&self.chain);
        Box::pin(async move {
            let first = (start_height - TNN_BASE) as usize;
            if first >= chain.len() {
                return Ok(Vec::new());
            }
            let last = (first + max.saturating_sub(1)).min(chain.len() - 1);
            Ok((first..=last).map(|i| chain[i]).collect())
        })
    }

    fn fetch_block_header<'a>(
        &'a self,
        _endpoint: &'a Endpoint,
        hash: BlockHash,
    ) -> Pin<Box<dyn Future<Output = Result<BlockHeader, SyncError>> + Send + 'a>>
    where
        Self: 'a,
    {
        let chain = Arc::clone(&self.chain);
        Box::pin(async move {
            chain
                .iter()
                .find(|h| h.hash() == hash)
                .copied()
                .ok_or_else(|| SyncError::FetchBlock {
                    hash: format!("{hash}"),
                    reason: "not in the fixture".into(),
                })
        })
    }
}

/// One full extension run over the fixture: returns the result, the
/// recorded `on_batch` sizes, and the shared ban hook.
async fn tnn_run(
    last_time: u32,
    policy: &PowPolicy,
    ban: &RecordingBan,
) -> (Result<u64, SyncError>, Vec<usize>) {
    let chain = tnn_chain(last_time);
    let fetcher = TnnFetcher {
        chain: Arc::new(chain.clone()),
    };
    let rows = [Checkpoint {
        height: TNN_BASE,
        hash: chain[0].hash(),
        nbits: chain[0].bits,
        time: chain[0].time,
        chainwork: U256::from_limbs([0; 4]),
        merkle_root: chain[0].hash(),
    }];
    let appended = Arc::new(Mutex::new(Vec::<usize>::new()));
    let res = extend_headers(
        &fetcher,
        &h3_endpoints(),
        &rows,
        TNN_BASE,
        TNN_BASE + TNN_SPAN + 1,
        TNN_BASE,
        Vec::new(),
        BlockHash::ZERO,
        TNN_BASE + TNN_SPAN,
        &P,
        policy,
        Hash256::ZERO,
        Instant::now() + Duration::from_secs(60),
        ban,
        &mut |batch| {
            appended.lock().unwrap().push(batch.len());
            Ok(())
        },
        &mut |through| Err(format!("no rewind expected (to {through})")),
    )
    .await;
    (res, appended.lock().unwrap().clone())
}

#[tokio::test]
async fn time_too_new_at_cap_accepted_one_second_later_refused_no_ban() {
    let ban = Arc::new(RecordingBan::default());
    let policy = PowPolicy::new(
        PolicyEngine::new(false),
        AuditPool::with_threads(2, Arc::new(FakeHasher::new(Vec::<u32>::new()))).unwrap(),
        ban.clone(),
    )
    .unwrap();

    // One wall read for both cases: the gate's own snapshot can only be
    // ≥ it — the accept side only widens that way, and the refuse side
    // runs first against the freshest read.
    let wall = wall_time();
    let cap = wall + MAX_FUTURE_BLOCK_TIME + DEFAULT_MAX_TIME_ADJUSTMENT;
    let end = TNN_BASE + TNN_SPAN;

    // REFUSE FIRST: one second past the cap. Refused, and the serving
    // peer is NOT banned — pre-F1 the driver banned through the generic
    // Gate height (the header sits above the cold-start zone, so the
    // old code's ban condition held).
    let (res, appended) = tnn_run((cap + 1) as u32, &policy, &ban).await;
    match res {
        Err(SyncError::Gate { height, reason }) => {
            assert_eq!(height, end);
            assert!(reason.contains("time-too-new"), "{reason}");
        }
        other => panic!("the cap + 1 s header must be refused: {other:?}"),
    }
    assert!(
        ban.calls.lock().unwrap().is_empty(),
        "time-too-new is Core's DoS-0 refusal: the peer stays usable"
    );
    assert_eq!(
        appended,
        vec![1],
        "only the anchor landed before the refusal"
    );

    // Accept: the cap itself (wall + 15 min + 70 min) — the header a
    // Core node with the largest allowed adjustment accepts is accepted
    // here too, and the round completes.
    let (res, appended) = tnn_run(cap as u32, &policy, &ban).await;
    assert_eq!(res.unwrap(), end, "the cap header is accepted");
    assert_eq!(
        appended,
        vec![1, TNN_SPAN as usize],
        "anchor + the full batch landed"
    );
    assert!(ban.calls.lock().unwrap().is_empty());
}
