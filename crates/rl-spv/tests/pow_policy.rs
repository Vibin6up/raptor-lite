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
//!   wiring (the real ~30 ms/hash path is too slow for unit tests).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rl_primitives::block::BlockHeader;
use rl_primitives::hash::Hash256;
use rl_spv::params::{MAINNET, NetworkParams};
use rl_spv::pow::pool::{AuditItem, AuditPool, pool_size, tip_window_threads};
use rl_spv::pow::verify::{
    HeaderClass, PeerBanHook, PolicyEngine, PolicyError, PowHasher, PowPolicy, SyncBatchItem,
    SyncContext, header_bytes, pow_within_target,
};
use rl_spv::pow::{HeaderMeta, ItemResult, PowParams, next_work_required};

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
// Pool size formula (PLAN §5.5: max(1, cores − 2))
// --------------------------------------------------------------------------

#[test]
fn pool_size_is_max_one_cores_minus_two() {
    assert_eq!(pool_size(0), 1);
    assert_eq!(pool_size(1), 1);
    assert_eq!(pool_size(2), 1);
    assert_eq!(pool_size(3), 1);
    assert_eq!(pool_size(4), 2);
    assert_eq!(pool_size(8), 6);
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
// P2-A4-F — the batch gate: tip-window PoW on up to 4 threads (ADR-0002)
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

/// The gate pool sizing formula: at most four threads, never all cores —
/// the wallet stays light (ADR-0002).
#[test]
fn tip_window_pool_is_capped_at_four_threads() {
    let n = tip_window_threads();
    assert!(
        (1..=4).contains(&n),
        "tip-window pool must use min(4, available_parallelism), got {n}"
    );
}
