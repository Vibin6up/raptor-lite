//! Segment integrity tests for the sync driver (P2-A5-1).
//!
//! Synthetic fixture chain: heights `0..=TIP`, every header at `powLimit`
//! (well inside the min-difficulty range, so `next_work_required`
//! deterministically returns `powLimit` — no DGW-span math). Three stub
//! peers on distinct /16s; checkpoints at heights 4 and 8 (plus the five
//! Core rows, which `CheckpointTable::load` requires).
//!
//! Pinned behaviour:
//! - a clean run reaches the announced tip and reports "synced";
//! - a segment that fails to end at the next checkpoint hash is banned and
//!   the segment is **refetched from another peer** (card body);
//! - a corrupt batch never lands in the store (validate-before-append);
//! - the §5.13 tip-agreement thresholds (2 agree → not synced; 3 on 2 /16s
//!   → synced; a disagreeing 4th → warning + 2 extra fetches);
//! - `SyncProgress` monotonicity and ETA sanity.
#![forbid(unsafe_code)]
// clippy's `allow-unwrap-in-tests` (clippy.toml) only covers code inside #[test]
// fns; this rig's helpers (stub fetcher, fixture builders) live outside them.
// Panicking on a broken fixture is the intended test behaviour, so relax the
// workspace deny for this file only.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rl_p2p::peer::manager::BadData;
use rl_p2p::peer::transport::Endpoint;
use rl_primitives::block::{BlockHash, BlockHeader};
use rl_spv::chain::wire_to_display;
use rl_spv::params::MAINNET;
use rl_spv::pow::pool::{AuditPool, pool_size};
use rl_spv::pow::verify::{PeerBanHook, PolicyEngine, PowHasher, PowPolicy};
use rl_spv::store::MAINNET as CORE_CPS;
use rl_spv::store::U256;
use rl_spv::store::{Checkpoint, CheckpointTable, Store};
use rl_spv::sync::{
    PeerTip, RunRequest, SegmentFetcher, SyncDriver, SyncError, SyncMode, SyncPhase, SyncProgress,
    TipAgreement,
};

/// Fixture chain tip (the height every stub peer announces).
const TIP: u64 = 12;
/// powLimit compact (mainnet, `CMainParams::powLimit`).
const POW_LIMIT: u32 = 0x2000_ffff;

// ---------------------------------------------------------- fixture chain

/// Deterministic fixture chain: `prev_block` links via `wire_to_display`
/// (pinned involution), `bits = powLimit`, increasing times.
fn build_chain(tip: u64) -> Vec<BlockHeader> {
    let mut headers = Vec::with_capacity(tip as usize + 1);
    let mut prev = BlockHash::ZERO;
    for h in 0..=tip {
        let hdr = BlockHeader {
            version: 0x04,
            prev_block: wire_to_display(&prev),
            merkle_root: BlockHash::ZERO,
            time: 1_700_000_000 + h as u32 * 10,
            bits: POW_LIMIT,
            nonce: h as u32,
        };
        prev = hdr.hash();
        headers.push(hdr);
    }
    headers
}

fn checkpoint(height: u64, header: &BlockHeader) -> Checkpoint {
    Checkpoint {
        height,
        hash: header.hash(),
        nbits: POW_LIMIT,
        time: header.time,
        chainwork: U256::from_limbs([0; 4]),
        merkle_root: header.hash(),
    }
}

/// Synthetic table: checkpoints at 4 and 8 (fixture chain) + the five Core
/// rows (`CheckpointTable::load` requires them hash-exact).
fn cps(chain: &[BlockHeader]) -> CheckpointTable {
    let mut entries = vec![checkpoint(4, &chain[4]), checkpoint(8, &chain[8])];
    entries.extend_from_slice(CORE_CPS);
    entries.sort_by_key(|c| c.height);
    CheckpointTable::load(&entries).expect("synthetic checkpoint table loads")
}

// ------------------------------------------------------------- stub fetcher

/// One-shot poison flags, keyed by endpoint string. Each is consumed by the
/// first `getheaders` reply it affects, so the *retry* is always clean.
#[derive(Default)]
struct Poison {
    /// Corrupt the end hash of the next segment-completing batch (stop !=
    /// ZERO) from this endpoint: flip the last header's nonce.
    bad_end: HashSet<String>,
    /// Corrupt the linkage of the second header of the next batch from this
    /// endpoint (zero its `prev_block`).
    bad_link: HashSet<String>,
}

#[derive(Clone)]
struct StubFetcher {
    chain: Arc<Vec<BlockHeader>>,
    poison: Arc<Mutex<Poison>>,
    /// `(endpoint, start_height, headers_returned)` per `getheaders` call.
    calls: Arc<Mutex<Vec<(String, u64, u64)>>>,
}

impl StubFetcher {
    fn new(chain: Vec<BlockHeader>, poison: Poison) -> Self {
        Self {
            chain: Arc::new(chain),
            poison: Arc::new(Mutex::new(poison)),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn calls(&self) -> Vec<(String, u64, u64)> {
        self.calls.lock().unwrap().clone()
    }
}

impl SegmentFetcher for StubFetcher {
    fn fetch_headers<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        _locator: BlockHash,
        start_height: u64,
        max: usize,
        stop: BlockHash,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<BlockHeader>, SyncError>> + Send + 'a>>
    where
        Self: 'a,
    {
        let chain = Arc::clone(&self.chain);
        let poison = Arc::clone(&self.poison);
        let calls = Arc::clone(&self.calls);
        let who = format!("{}:{}", endpoint.host, endpoint.port);
        Box::pin(async move {
            // At most `max` headers, first at `start_height` (Core's
            // getheaders semantics: MAX_HEADERS_RESULTS bounds the reply).
            let last = (start_height + max as u64 - 1).min(chain.len() as u64 - 1);
            let mut out: Vec<BlockHeader> = Vec::new();
            for h in start_height..=last {
                let mut hdr = chain[h as usize];
                let p = poison.lock().unwrap();
                if p.bad_link.contains(&who) && h == start_height + 1 {
                    hdr.prev_block = BlockHash::ZERO;
                }
                drop(p);
                out.push(hdr);
            }
            {
                let mut p = poison.lock().unwrap();
                if stop != BlockHash::ZERO {
                    if p.bad_end.remove(&who)
                        && let Some(last_hdr) = out.last_mut()
                    {
                        last_hdr.nonce += 1;
                    }
                } else if p.bad_link.remove(&who) {
                    // Non-segment-completing batch: the linkage poison was
                    // consumed without firing (batch shorter than 2).
                }
            }
            calls
                .lock()
                .unwrap()
                .push((who.clone(), start_height, out.len() as u64));
            Ok(out)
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

// --------------------------------------------------------------- test rig

/// A [`PowHasher`] that hashes everything to zero (fixture headers never
/// reach the PoW gate — they sit below the newest checkpoint height — so
/// this is only the pool's idle hasher).
#[derive(Debug, Clone, Copy)]
struct ZeroHasher;

impl PowHasher for ZeroHasher {
    fn pow_hash(&self, _header: &[u8; 80]) -> [u8; 32] {
        [0u8; 32]
    }
}

struct NoopHook;

impl PeerBanHook for NoopHook {
    fn ban(&self, _peer: &str, _height: u64) {}
}

fn ep(host: &str) -> Endpoint {
    Endpoint::parse(host).unwrap()
}

const PEERS: [&str; 3] = ["10.1.0.1:10226", "10.2.0.1:10226", "10.3.0.1:10226"];

fn endpoints() -> Vec<Endpoint> {
    PEERS.iter().map(|p| ep(p)).collect()
}

fn tips() -> Vec<PeerTip> {
    PEERS
        .iter()
        .map(|p| PeerTip {
            endpoint: ep(p),
            height: TIP,
        })
        .collect()
}

fn tmp_dir(tag: &str) -> std::path::PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let p = std::env::temp_dir().join(format!(
        "rl-spv-sync-segments-{}-{}-{tag}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// Run the driver to completion against the stub peers and return the
/// report plus the fetcher (for call-log assertions) and the store dir
/// (the run closed the store; reopen with `Store::open` to inspect).
fn run_sync(poison: Poison) -> (rl_spv::sync::SyncReport, StubFetcher, std::path::PathBuf) {
    let chain = build_chain(TIP);
    let table = cps(&chain);
    let dir = tmp_dir("run");
    let mut store = Store::open_cold(&dir, 4).unwrap();
    let policy = PowPolicy::new(
        PolicyEngine::new(false),
        AuditPool::with_threads(pool_size(2), Arc::new(ZeroHasher)).expect("audit pool builds"),
        Arc::new(NoopHook),
    );
    let fetcher = StubFetcher::new(chain, poison);
    let mut driver =
        SyncDriver::with_fetcher(MAINNET, policy, fetcher.clone(), build_chain(0)[0].hash());
    let report = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(driver.run(
            &mut store,
            &endpoints(),
            &tips(),
            &RunRequest {
                cps_override: Some(&table),
                mode: SyncMode::Base(4),
                resume_from: None,
                deadline: None,
            },
        ))
        .expect("sync run succeeds");
    (report, fetcher, dir)
}

fn reopened(dir: &std::path::Path) -> Store {
    Store::open(dir).expect("store reopens")
}

fn ban_endpoints(report: &rl_spv::sync::SyncReport) -> BTreeMap<String, BadData> {
    report
        .bans
        .entries()
        .iter()
        .map(|b| (format!("{}:{}", b.endpoint.host, b.endpoint.port), b.reason))
        .collect()
}

// ------------------------------------------------------------------- tests

#[test]
fn clean_run_reaches_tip_and_syncs() {
    let (report, fetcher, dir) = run_sync(Poison::default());

    assert!(
        report.decision.synced,
        "3 peers on 3 /16s at the tip => synced"
    );
    assert_eq!(report.decision.consensus, Some(TIP));
    assert!(report.bans.entries().is_empty(), "no bans on a clean run");
    assert!(
        report.progress.is_synced(),
        "progress reaches the Synced phase"
    );
    assert!(report.progress.eta.is_none(), "eta cleared once synced");

    let mut store = reopened(&dir);
    assert_eq!(store.dat.tip_height(), Some(TIP));
    let chain = build_chain(TIP);
    assert_eq!(
        store.read_header(4).unwrap().hash(),
        chain[4].hash(),
        "base record"
    );
    assert_eq!(
        store.read_header(TIP).unwrap().hash(),
        chain[TIP as usize].hash(),
        "tip landed"
    );

    // Every batch the stub served was clean: no refetch happened.
    let calls = fetcher.calls();
    assert!(
        !calls
            .iter()
            .any(|(who, start, _)| *start == 5 && who.as_str() == "10.3.0.1:10226"),
        "no third peer needed on a clean run: {calls:?}"
    );
}

#[test]
fn segment_end_hash_mismatch_is_refetched_from_another_peer() {
    // The peer that serves the first segment-completing batch (rotation
    // starts at 10.2.0.1 after the cold-start pick) ends the batch at a
    // hash that misses the checkpoint row: ban + refetch from a different
    // peer.
    let poison = Poison {
        bad_end: HashSet::from(["10.2.0.1:10226".to_string()]),
        ..Default::default()
    };
    let (report, fetcher, dir) = run_sync(poison);

    assert!(
        report.decision.synced,
        "the run still completes after the refetch"
    );
    let bans = ban_endpoints(&report);
    assert_eq!(
        bans,
        BTreeMap::from([("10.2.0.1:10226".to_string(), BadData::MalformedMessage)]),
        "the misbehaving peer is banned"
    );

    let calls = fetcher.calls();
    let refetch = calls
        .iter()
        .filter(|(_who, start, _)| *start == 5)
        .map(|(who, _, _)| who.as_str())
        .collect::<Vec<_>>();
    assert!(
        refetch.contains(&"10.2.0.1:10226") && refetch.iter().any(|w| *w != "10.2.0.1:10226"),
        "segment h5..h8 served twice, the second time by another peer: {calls:?}"
    );

    let mut store = reopened(&dir);
    let chain = build_chain(TIP);
    assert_eq!(
        store.read_header(8).unwrap().hash(),
        chain[8].hash(),
        "the checkpoint-end record is the genuine one"
    );
    assert_eq!(store.dat.tip_height(), Some(TIP));
}

#[test]
fn corrupt_segment_never_lands_in_the_store() {
    // Both candidates of the first segment serve a batch whose second
    // header breaks linkage; both are banned and the batch is discarded
    // whole — the clean third peer's copy is what lands.
    let poison = Poison {
        bad_link: HashSet::from(["10.2.0.1:10226".to_string(), "10.3.0.1:10226".to_string()]),
        ..Default::default()
    };
    let (report, _fetcher, dir) = run_sync(poison);

    assert!(report.decision.synced, "the run still completes");
    let bans = ban_endpoints(&report);
    assert_eq!(
        bans.get("10.2.0.1:10226"),
        Some(&BadData::MalformedMessage),
        "first corrupt server banned"
    );
    assert_eq!(
        bans.get("10.3.0.1:10226"),
        Some(&BadData::MalformedMessage),
        "second corrupt server banned"
    );

    let mut store = reopened(&dir);
    let chain = build_chain(TIP);
    for h in 5..=TIP {
        assert_eq!(
            store.read_header(h).unwrap().hash(),
            chain[h as usize].hash(),
            "height {h} holds the genuine header (corrupt batches never landed)"
        );
    }
}

// ----------------------------------------------------- tip agreement (§5.13)

#[test]
fn tip_agreement_two_peers_is_not_synced() {
    let a = TipAgreement::default();
    let d = a.decide(
        &[
            PeerTip {
                endpoint: ep("10.1.0.1:10226"),
                height: 100,
            },
            PeerTip {
                endpoint: ep("10.2.0.1:10226"),
                height: 100,
            },
        ],
        100,
    );
    assert!(!d.synced, "2 agreeing peers < MIN_TIP_PEERS=3");
    assert_eq!(d.consensus, None);
    assert_eq!(d.target, 100);
}

#[test]
fn tip_agreement_three_peers_on_two_sixteens_is_synced() {
    let a = TipAgreement::default();
    let d = a.decide(
        &[
            PeerTip {
                endpoint: ep("10.1.0.1:10226"),
                height: 100,
            },
            PeerTip {
                endpoint: ep("10.1.0.9:10226"),
                height: 100,
            },
            PeerTip {
                endpoint: ep("10.2.0.1:10226"),
                height: 100,
            },
        ],
        100,
    );
    assert!(d.synced, "3 peers on >=2 /16s at the local tip => synced");
    assert_eq!(d.consensus, Some(100));
    assert_eq!(d.sixteen_groups, 2);
    assert!(d.warnings.is_empty());
    assert_eq!(d.extra_fetch_peers, 0);
}

#[test]
fn tip_agreement_disagreeing_fourth_peer_warns_and_fetches_twice() {
    let a = TipAgreement::default();
    let tips = vec![
        PeerTip {
            endpoint: ep("10.1.0.1:10226"),
            height: 100,
        },
        PeerTip {
            endpoint: ep("10.1.0.9:10226"),
            height: 100,
        },
        PeerTip {
            endpoint: ep("10.2.0.1:10226"),
            height: 100,
        },
        PeerTip {
            endpoint: ep("10.3.0.1:10226"),
            height: 101,
        }, // disagrees, in band
    ];
    let d = a.decide(&tips, 100);
    assert!(!d.synced, "disagreement => not synced");
    assert!(!d.warnings.is_empty(), "a warning is raised");
    assert_eq!(d.extra_fetch_peers, 2, "fetch headers from 2 more peers");
    assert_eq!(d.target, 101, "follow most work");
}

// -------------------------------------------------- SyncProgress semantics

#[test]
fn progress_is_monotonic_and_eta_is_sane() {
    let mut p = SyncProgress::new(0, 10_000, 5);
    assert_eq!(p.phase, SyncPhase::HeaderSync);

    assert!(p.advance(500));
    assert!(!p.advance(499), "lower heights are ignored");
    assert!(!p.advance(500), "equal heights are ignored");
    assert_eq!(p.height, 500);
    assert_eq!(p.remaining(), 9_500);

    p.update_eta(100.0); // 9500 headers / 100 per second
    assert_eq!(p.eta, Some(95));
    assert!(p.advance(600));
    p.update_eta(100.0);
    assert_eq!(p.eta, Some(94), "eta shrinks as we advance");
    assert!(p.eta.unwrap() < 95);
    p.update_eta(0.0);
    assert_eq!(p.eta, None, "rate <= 0 clears the estimate");

    assert!(p.transition_to(SyncPhase::AuditDrain));
    assert_eq!(p.phase_events, 1);
    assert!(
        !p.transition_to(SyncPhase::AuditDrain),
        "no event when the phase is unchanged"
    );
    assert_eq!(p.phase_events, 1);
    assert!(!p.is_synced());
    assert!(p.transition_to(SyncPhase::Synced));
    assert!(p.is_synced());
    assert_eq!(p.phase_events, 2);
}

// ------------------------------------------------------------ deadline path

#[test]
fn expired_deadline_stops_the_run_typed() {
    let chain = build_chain(TIP);
    let table = cps(&chain);
    let dir = tmp_dir("deadline");
    let mut store = Store::open_cold(&dir, 4).unwrap();
    let policy = PowPolicy::new(
        PolicyEngine::new(false),
        AuditPool::with_threads(pool_size(2), Arc::new(ZeroHasher)).expect("audit pool builds"),
        Arc::new(NoopHook),
    );
    let fetcher = StubFetcher::new(chain, Poison::default());
    let mut driver =
        SyncDriver::with_fetcher(MAINNET, policy, fetcher.clone(), build_chain(0)[0].hash());
    let past = Instant::now() - std::time::Duration::from_millis(5);
    let err = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(driver.run(
            &mut store,
            &endpoints(),
            &tips(),
            &RunRequest {
                cps_override: Some(&table),
                mode: SyncMode::Base(4),
                resume_from: None,
                deadline: Some(past),
            },
        ))
        .expect_err("an already-expired deadline must stop the run");
    assert!(
        matches!(err, SyncError::Deadline),
        "deadline surfaces as the typed SyncError::Deadline, got {err:?}"
    );
}
