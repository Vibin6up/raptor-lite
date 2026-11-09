//! P4F-18: the verified mark ratchets past the tip window.
//!
//! P4F-T1 pinned the failure: once the stored chain is more than the tip
//! window (720) above the audit base, `pow_verified_through` never moves —
//! every pass requeued the same headers with fresh batch ids, the drain
//! never waited in production, and the mark reset each run. These tests
//! pin the fix: repeated passes carry the mark up to the tip-window base
//! and on to the tip, a failing audit stops the mark below itself and
//! rolls the store back, and the mark never claims an unfinished audit.
//!
//! The driver's production drain now waits a bounded time
//! (`AUDIT_DRAIN_CAP`), so a slow auditor that outruns the cap settles in
//! *later* runs — exactly the ratchet under test.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test helpers panic on failure (clippy.toml intent)

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use rl_p2p::peer::transport::Endpoint;
use rl_primitives::block::{BlockHash, BlockHeader};
use rl_spv::params::{MAINNET, NetworkParams};
use rl_spv::pow::pool::AuditPool;
use rl_spv::pow::verify::{PeerBanHook, PolicyEngine, PowHasher, PowPolicy};
use rl_spv::pow::{HeaderMeta, PowParams, next_work_required};
use rl_spv::store::{Checkpoint, CheckpointTable, MAINNET as CORE_CPS, Store, U256};
use rl_spv::sync::{PeerTip, RunRequest, SegmentFetcher, SyncDriver, SyncError, SyncMode};

/// The network under test (the only network with embedded checkpoints +
/// shipped difficulty params, P2-A3).
const P: NetworkParams = MAINNET;
/// Chain length = the tip window (720) + 200 headers past it — the aged
/// mainnet shape (P4F-T1) at unit scale.
const TIP: u64 = 920;
/// Height above which every header is inside the run's tip window
/// (gated synchronously when stored; never audited).
const WINDOW_BASE: u64 = 200;
/// MAINNET's powLimit compact (the fixture's difficulty floor).
const POW_LIMIT: u32 = 0x2000_ffff;

// --------------------------------------------------------------------------
// Hasher seams
// --------------------------------------------------------------------------

/// Passes every PoW (zero hash ≤ any target) except headers whose nonce
/// (height, in this fixture) is below `slow_below`, which sleep `delay`
/// each: a backlog that outruns the run's bounded drain cap (P4F-18).
/// The window's headers (≥ `slow_below`) stay instant, so the synchronous
/// gate — which shares this hasher — never slows down.
#[derive(Clone)]
struct SlowBelow {
    slow_below: u64,
    delay: Duration,
}

impl PowHasher for SlowBelow {
    fn pow_hash(&self, header: &[u8; 80]) -> [u8; 32] {
        let nonce = u32::from_le_bytes(header[76..80].try_into().unwrap()) as u64;
        if nonce < self.slow_below {
            std::thread::sleep(self.delay);
        }
        [0u8; 32]
    }
}

/// Passes every PoW instantly except one nonce, which fails (max u256):
/// a bad header deep in the audit class.
#[derive(Clone)]
struct FailNonce {
    fail_nonce: u32,
}

impl PowHasher for FailNonce {
    fn pow_hash(&self, header: &[u8; 80]) -> [u8; 32] {
        let nonce = u32::from_le_bytes(header[76..80].try_into().unwrap());
        if nonce == self.fail_nonce {
            [0xff; 32] // max u256 > any target ⇒ BadPoW
        } else {
            [0x00; 32]
        }
    }
}

#[derive(Default)]
struct RecordingBan {
    calls: std::sync::Mutex<Vec<(String, u64)>>,
}

impl PeerBanHook for RecordingBan {
    fn ban(&self, peer: &str, height: u64) {
        self.calls.lock().unwrap().push((peer.to_string(), height));
    }
}

// --------------------------------------------------------------------------
// Fixture chain (the pow_policy h3 pattern)
// --------------------------------------------------------------------------

fn params(newest_cp: u64) -> NetworkParams {
    NetworkParams {
        newest_checkpoint_height: newest_cp,
        ..P
    }
}

/// Fixture chain `base..=tip` with per-height nBits the A3 engine expects
/// (the difficulty window never reaches before `base` — the sync_segments
/// P3-H2 pattern).
fn chain(base: u64, tip: u64) -> Vec<BlockHeader> {
    let mut headers = Vec::with_capacity((tip - base + 1) as usize);
    let mut metas: Vec<HeaderMeta> = Vec::new();
    let mut prev = BlockHash::ZERO;
    for h in base..=tip {
        // `metas` is positional (index `x − base` holds height `x`); the
        // difficulty window is the up-to-61 stored headers before `h`.
        let start = ((h - base) as usize).saturating_sub(61);
        let bits = if h <= base {
            POW_LIMIT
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

fn cp(height: u64, header: &BlockHeader) -> Checkpoint {
    Checkpoint {
        height,
        hash: header.hash(),
        nbits: POW_LIMIT,
        time: header.time,
        chainwork: U256::from_limbs([0; 4]),
        merkle_root: header.hash(),
    }
}

/// Synthetic table: the base row (`SyncMode::Base` requires it) plus the
/// five Core rows `CheckpointTable::load` demands.
fn cps(t: &[BlockHeader], base: u64) -> CheckpointTable {
    let mut entries = vec![cp(base, &t[0])];
    entries.extend_from_slice(CORE_CPS);
    entries.sort_by_key(|c| c.height);
    CheckpointTable::load(&entries).expect("synthetic checkpoint table loads")
}

/// Serves a fixed chain: `getheaders` returns `start_height..=(start + max
/// − 1)` clipped to the chain and to `serve_to` (empty past either) — a
/// quorum that announces a tip but serves only up to `serve_to` (the
/// P4F-19 "quorum withdraws" shape).
#[derive(Clone)]
struct Fetcher {
    /// Store base height of `chain[0]` (the vector is positional).
    base: u64,
    chain: Arc<Vec<BlockHeader>>,
    /// Highest height this fetcher serves (empty replies above it).
    serve_to: u64,
}

impl SegmentFetcher for Fetcher {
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
        let serve_to = self.serve_to;
        Box::pin(async move {
            let tip_h = (base + chain.len() as u64 - 1).min(serve_to);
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
                    reason: "not in the fixture chain".to_string(),
                })
        })
    }
}

const PEERS: [&str; 3] = ["10.1.0.1:10226", "10.2.0.1:10226", "10.3.0.1:10226"];

fn endpoints() -> Vec<Endpoint> {
    PEERS.iter().map(|p| Endpoint::parse(p).unwrap()).collect()
}

fn tips(tip: u64) -> Vec<PeerTip> {
    PEERS
        .iter()
        .map(|p| PeerTip {
            endpoint: Endpoint::parse(p).unwrap(),
            height: tip,
        })
        .collect()
}

fn tmp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("rl-spv-p4f18-{}-{}", tag, std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// One driver pass against the stub peers in `dir`: every peer announces
/// `tips_height` and serves headers only up to `serve_to` (empty replies
/// past it — a quorum that announced further than it serves, P4F-19).
/// `drain_floor` is the drain-wait test seam: `Some` overrides the
/// production cap, `None` is production (the driver's bounded
/// `AUDIT_DRAIN_CAP`). A non-empty store resumes from its stored tip.
fn run_pass_cfg(
    dir: &std::path::Path,
    policy: &PowPolicy,
    chain: &Arc<Vec<BlockHeader>>,
    table: &CheckpointTable,
    drain_floor: Option<Duration>,
    tips_height: u64,
    serve_to: u64,
) -> rl_spv::sync::SyncReport {
    let mut store = Store::open_cold(dir, 0).unwrap();
    let resume = if store.dat.is_empty() {
        None
    } else {
        store.dat.tip_height()
    };
    let fetcher = Fetcher {
        base: 0,
        chain: Arc::clone(chain),
        serve_to,
    };
    let genesis = chain[0].hash();
    let mut driver = SyncDriver::with_fetcher(params(0), policy.clone(), fetcher, genesis);
    if let Some(floor) = drain_floor {
        driver = driver.with_drain_floor(floor);
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(driver.run(
            &mut store,
            &endpoints(),
            &tips(tips_height),
            &RunRequest {
                cps_override: Some(table),
                mode: SyncMode::Base(0),
                resume_from: resume,
                deadline: None,
            },
        ))
        .expect("sync run succeeds")
}

/// One driver pass where every peer serves its announced tip (the shape of
/// the earlier tests): [`run_pass_cfg`] at the chain's own tip.
fn run_pass(
    dir: &std::path::Path,
    policy: &PowPolicy,
    chain: &Arc<Vec<BlockHeader>>,
    table: &CheckpointTable,
    drain_floor: Option<Duration>,
) -> rl_spv::sync::SyncReport {
    let tip = chain.len() as u64 - 1;
    run_pass_cfg(dir, policy, chain, table, drain_floor, tip, tip)
}

// --------------------------------------------------------------------------
// Tests
// --------------------------------------------------------------------------

/// The ratchet (decision 1): on a chain a tip window + 200 headers above
/// the audit base, a first run whose drain cap outruns the slow auditor
/// lands the mark partway up the backlog; the next pass requeues the tail
/// above the mark (P4F-19: a prior run's tip window is no longer trusted —
/// the live tail is skipped) and carries the mark to the tip from settled
/// audits; a caught-up pass requeues nothing.
#[test]
fn repeated_runs_ratchet_the_mark_past_the_tip_window() {
    let dir = tmp_dir("ratchet");
    let chain = Arc::new(chain(0, TIP));
    let table = cps(&chain, 0);
    // One worker × 25 ms/item: the 200-header backlog takes 5 s — longer
    // than the production drain cap (4 s), so the first run's drain
    // times out mid-backlog (batches settle oldest-first: the first two,
    // heights 1..=128, finish by 3.2 s).
    let pool = AuditPool::with_threads(
        1,
        Arc::new(SlowBelow {
            slow_below: WINDOW_BASE,
            delay: Duration::from_millis(25),
        }),
    )
    .expect("audit pool builds");
    let policy = PowPolicy::new(
        PolicyEngine::new(false),
        pool,
        Arc::new(RecordingBan::default()),
    )
    .unwrap();

    // Run 1 — production shape (bounded cap): synced (the tip window is
    // gated synchronously) but the mark sits mid-backlog, below the
    // window base, and below the lowest unfinished audit.
    let r1 = run_pass(&dir, &policy, &chain, &table, None);
    assert!(r1.decision.synced, "synced waits for the tip window only");
    assert!(
        r1.audit.queued >= WINDOW_BASE,
        "every out-of-window header queued ({} queued)",
        r1.audit.queued
    );
    assert!(
        (0..WINDOW_BASE).contains(&r1.pow_audited_through) && r1.pow_audited_through > 0,
        "the mark ratcheted partway up the backlog ({}) but not past the \
         window base {WINDOW_BASE}",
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

    // Run 2 — same pool (it kept hashing after run 1's return): step 3b
    // requeues the stored tail above the mark up to the pre-download tip
    // (P4F-19: a prior run's tip window is no longer trusted — its gate ran
    // under that run's target, not this run's; what the pool still holds —
    // the live tail — is skipped), the drain settles the rest, and the
    // mark reaches the tip from settled audits.
    let r2 = run_pass(&dir, &policy, &chain, &table, None);
    assert!(
        r2.audit.queued <= TIP - r1.pow_audited_through,
        "the tail above the mark is requeued once ({} queued; the mark sat at \
         {}; the live tail is skipped — P4F-19)",
        r2.audit.queued,
        r1.pow_audited_through
    );
    assert_eq!(
        r2.pow_audited_through, TIP,
        "the mark reaches the tip once the backlog is settled"
    );

    // Run 3 — caught up: nothing to requeue, the persisted mark held.
    let r3 = run_pass(&dir, &policy, &chain, &table, None);
    assert_eq!(r3.audit.queued, 0, "no stored header needs re-audit");
    assert_eq!(r3.pow_audited_through, TIP);
}

/// A failing audit (decision 1: the mark never passes an unfinished or
/// failed audit): a bad PoW deep in the audit class fails its batch, the
/// branch is dropped below it, the mark stops below the failed height —
/// and the next pass (same store, refetching from a peer) fails it again:
/// the ratchet never climbs past the failure.
#[test]
fn a_failed_audit_stops_the_ratchet_and_rolls_back() {
    const FAIL_NONCE: u32 = 150; // deep in the audit class (≤ 200)
    let dir = tmp_dir("late-fail");
    let chain = Arc::new(chain(0, TIP));
    let table = cps(&chain, 0);
    let bans = Arc::new(RecordingBan::default());
    let pool = AuditPool::with_threads(
        2,
        Arc::new(FailNonce {
            fail_nonce: FAIL_NONCE,
        }),
    )
    .expect("audit pool builds");
    let policy = PowPolicy::new(PolicyEngine::new(false), pool, bans.clone()).unwrap();

    // Run 1 — cold: the whole backlog settles fast; the failing header's
    // batch fails → rollback below it, ban, not synced. The mark stops
    // below the failed height (the rest of its batch passed, but the
    // store no longer holds the failed suffix).
    let r1 = run_pass(&dir, &policy, &chain, &table, None);
    assert_eq!(r1.audit.failed, 1, "the bad header fails its batch");
    assert!(
        !r1.decision.synced,
        "the rollback drops the tip below the agreed target — not synced"
    );
    let store = Store::open(&dir).unwrap();
    assert_eq!(
        store.dat.tip_height().unwrap(),
        u64::from(FAIL_NONCE) - 1,
        "the branch is dropped below the failed height"
    );
    assert!(
        r1.pow_audited_through < u64::from(FAIL_NONCE),
        "mark {} must stop below the failed height {FAIL_NONCE}",
        r1.pow_audited_through
    );
    assert!(
        bans.calls
            .lock()
            .unwrap()
            .iter()
            .any(|(_, h)| *h == u64::from(FAIL_NONCE)),
        "the serving peer of the failed header is banned"
    );

    // Run 2 — same store: the resync refetches the range and the same
    // bad header fails again; the mark stays put (never past the failure).
    let pool2 = AuditPool::with_threads(
        2,
        Arc::new(FailNonce {
            fail_nonce: FAIL_NONCE,
        }),
    )
    .expect("audit pool builds");
    let policy2 = PowPolicy::new(PolicyEngine::new(false), pool2, bans.clone()).unwrap();
    let r2 = run_pass(&dir, &policy2, &chain, &table, None);
    assert_eq!(r2.audit.failed, 1, "the refetched bad header fails again");
    assert!(!r2.decision.synced);
    let store = Store::open(&dir).unwrap();
    assert_eq!(
        store.dat.tip_height().unwrap(),
        u64::from(FAIL_NONCE) - 1,
        "the store stays rolled back below the failed height"
    );
    assert!(
        r2.pow_audited_through < u64::from(FAIL_NONCE),
        "mark {} still stops below the failed height {FAIL_NONCE}",
        r2.pow_audited_through
    );
}

/// Two runs over one store, each with a fresh pool (two processes, P4F-19
/// decision 1): run A's quorum announces a high target but serves only to
/// 1200, so the run ends there with Audit-class headers unsettled — and
/// its pool dies with the process; run B announces a lower target, so its
/// tip window (heights > 1500 − 720 = 780) no longer covers the gap run A
/// left. Step 7 may count a stored height only if THIS run verified it —
/// its own download (gated synchronously at storage) or a settled audit —
/// so run B must re-audit the whole gap, not trust it.
#[test]
fn two_runs_a_lower_target_cannot_trust_unaudited_gap() {
    const A_TARGET: u64 = 2000; // run A's announced target
    const A_SERVE_TO: u64 = 1200; // ...but its quorum serves only this far
    const B_TARGET: u64 = 1500; // run B's (lower) announced target

    let dir = tmp_dir("target-drop");
    let chain = Arc::new(chain(0, A_TARGET));
    let table = cps(&chain, 0);

    // Run A — high target, serving stops at A_SERVE_TO: the run stores
    // 0..=A_SERVE_TO, then every peer goes empty at A_SERVE_TO + 1 (a full
    // rotation lowers the target to the local tip and the pass ends).
    // Every stored header is Audit class (≤ A_TARGET − 720 = 1280), so
    // none passed a synchronous gate; the slow single-threaded pool
    // settles a fraction of the backlog inside the 4 s drain cap, and the
    // process exits with the rest unsettled — its pool dies with it.
    let r1: rl_spv::sync::SyncReport;
    {
        let pool = AuditPool::with_threads(
            1,
            Arc::new(SlowBelow {
                slow_below: A_SERVE_TO + 1,
                delay: Duration::from_millis(25),
            }),
        )
        .expect("audit pool builds");
        let policy = PowPolicy::new(
            PolicyEngine::new(false),
            pool,
            Arc::new(RecordingBan::default()),
        )
        .unwrap();
        r1 = run_pass_cfg(&dir, &policy, &chain, &table, None, A_TARGET, A_SERVE_TO);
    }
    {
        let store = Store::open(&dir).unwrap();
        assert_eq!(
            store.dat.tip_height().unwrap(),
            A_SERVE_TO,
            "run A stored up to the quorum's served tip"
        );
    }
    assert!(
        !r1.decision.synced,
        "run A ended short of the agreed target ({} vs {A_TARGET})",
        A_SERVE_TO
    );
    assert_eq!(
        r1.audit.queued, A_SERVE_TO,
        "every stored header queued for background audit (Audit class ≤ 1280)"
    );
    assert!(
        r1.pow_audited_through > 0 && r1.pow_audited_through < 781,
        "the mark settled partway up the backlog ({}) — the rest died with the pool",
        r1.pow_audited_through
    );

    // Run B — fresh pool (fresh process), lower target: its window no
    // longer covers the gap (run A's mark, A_SERVE_TO] that never settled.
    let pool_b = AuditPool::with_threads(
        2,
        Arc::new(SlowBelow {
            slow_below: 0, // every nonce ≥ 0 → instant
            delay: Duration::from_millis(25),
        }),
    )
    .expect("audit pool builds");
    let policy_b = PowPolicy::new(
        PolicyEngine::new(false),
        pool_b,
        Arc::new(RecordingBan::default()),
    )
    .unwrap();
    let r2 = run_pass_cfg(&dir, &policy_b, &chain, &table, None, B_TARGET, A_TARGET);
    {
        let store = Store::open(&dir).unwrap();
        assert_eq!(
            store.dat.tip_height().unwrap(),
            B_TARGET,
            "run B downloaded up to its target"
        );
    }
    assert!(r2.decision.synced, "run B reached its target");
    assert_eq!(
        r2.audit.passed, r2.audit.queued,
        "the requeue settled inside the drain ({} passed)",
        r2.audit.passed
    );

    // The mark may extend over heights run B verified itself: the requeue
    // (contiguous, from run A's mark up to the pre-download tip) plus its
    // own download (gated synchronously at storage, heights > 780). The
    // gap the quorum's retreat left — stored by run A, above run B's
    // window base, audited by neither run — the mark must not pass.
    let reach = r1.pow_audited_through + r2.audit.queued;
    let dl_start = A_SERVE_TO + 1; // run B's first downloaded height
    let trusted_reach = if reach + 1 == dl_start {
        B_TARGET
    } else {
        reach
    };
    assert!(
        r2.pow_audited_through <= trusted_reach,
        "mark {} passed height {} — stored by run A, never audited (run B requeued \
         only to {reach}) and not gated by run B (below its window base 781)",
        r2.pow_audited_through,
        trusted_reach + 1
    );

    // Run C — caught up: nothing to requeue, the mark held.
    let pool_c = AuditPool::with_threads(
        1,
        Arc::new(SlowBelow {
            slow_below: 0,
            delay: Duration::from_millis(25),
        }),
    )
    .expect("audit pool builds");
    let policy_c = PowPolicy::new(
        PolicyEngine::new(false),
        pool_c,
        Arc::new(RecordingBan::default()),
    )
    .unwrap();
    let r3 = run_pass_cfg(&dir, &policy_c, &chain, &table, None, B_TARGET, A_TARGET);
    assert_eq!(r3.audit.queued, 0, "no stored header needs re-audit");
    assert_eq!(r3.pow_audited_through, B_TARGET);
}
