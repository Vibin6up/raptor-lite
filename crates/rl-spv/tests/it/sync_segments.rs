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

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rl_p2p::peer::manager::BadData;
use rl_p2p::peer::transport::Endpoint;
use rl_primitives::block::{BlockHash, BlockHeader};
use rl_spv::params::{MAINNET, NetworkParams};
use rl_spv::pow::pool::{AuditPool, pool_size};
use rl_spv::pow::verify::{
    HeaderClass, PeerBanHook, PolicyEngine, PowHasher, PowPolicy, SyncContext, header_bytes,
};
use rl_spv::pow::{HeaderMeta, PowParams, next_work_required};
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

/// Deterministic fixture chain: `prev_block` links via the parent's stored
/// (wire) hash as-is (P2-BO-2), `bits = powLimit`, increasing times.
fn build_chain(tip: u64) -> Vec<BlockHeader> {
    let mut headers = Vec::with_capacity(tip as usize + 1);
    let mut prev = BlockHash::ZERO;
    for h in 0..=tip {
        let hdr = BlockHeader {
            version: 0x04,
            prev_block: prev,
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

/// Fixture chain whose nBits are *correct per height* (P3-H2's 2,000-header
/// batch runs past `nPowDGWHeight`, where `next_work_required` is no longer
/// the fail-closed `powLimit`): for every `h > 4` the bits are what the
/// driver computes for the header at `h` — the difficulty engine over the
/// same prior window the driver builds (store base 4, so the window never
/// reaches earlier than 4 and is shorter than 61 until `h >= 64`).
fn build_chain_pow(tip: u64) -> Vec<BlockHeader> {
    let mut headers = Vec::with_capacity(tip as usize + 1);
    let mut metas: Vec<HeaderMeta> = Vec::new();
    let mut prev = BlockHash::ZERO;
    for h in 0..=tip {
        let start = (h as usize).saturating_sub(61).max(4).min(h as usize);
        let bits = if h <= 4 {
            POW_LIMIT
        } else {
            next_work_required(&metas[start..h as usize], &PowParams::MAINNET).0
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
    /// Per-endpoint chain overrides (the audit-failure rig: the bad peer
    /// serves its own fork). Endpoints without an override serve `chain`.
    overrides: Arc<Mutex<BTreeMap<String, Arc<Vec<BlockHeader>>>>>,
}

impl StubFetcher {
    fn new(chain: Vec<BlockHeader>, poison: Poison) -> Self {
        Self {
            chain: Arc::new(chain),
            poison: Arc::new(Mutex::new(poison)),
            calls: Arc::new(Mutex::new(Vec::new())),
            overrides: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// Make `ep` serve `chain` instead of the default (the good peers keep
    /// serving the default chain).
    fn serving(self, ep: &str, chain: Vec<BlockHeader>) -> Self {
        self.overrides
            .lock()
            .unwrap()
            .insert(ep.to_string(), Arc::new(chain));
        self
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
        let who = format!("{}:{}", endpoint.host, endpoint.port);
        let chain = {
            let o = self.overrides.lock().unwrap();
            o.get(&who)
                .cloned()
                .unwrap_or_else(|| Arc::clone(&self.chain))
        };
        let poison = Arc::clone(&self.poison);
        let calls = Arc::clone(&self.calls);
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

/// A [`PowHasher`] that records every preimage it hashes (P3-H2: the set of
/// background `pow_hash` calls must be exactly the Audit class).
#[derive(Clone, Default)]
struct CountingHasher {
    seen: Arc<Mutex<HashSet<[u8; 80]>>>,
}

impl PowHasher for CountingHasher {
    fn pow_hash(&self, header: &[u8; 80]) -> [u8; 32] {
        self.seen.lock().unwrap().insert(*header);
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
    )
    .unwrap();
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

/// As [`run_sync`] but with caller-supplied announced tips — the Fable
/// F015/F018 repro rig (a liar announcing `TIP + 500`). Returns the raw
/// `Result` so the test asserts the run is `Ok` (it used to be
/// `Err(NoSegment)`).
fn run_sync_with_tips(
    poison: Poison,
    tips: Vec<PeerTip>,
) -> (
    Result<rl_spv::sync::SyncReport, rl_spv::sync::SyncError>,
    StubFetcher,
    std::path::PathBuf,
) {
    let chain = build_chain(TIP);
    let table = cps(&chain);
    let dir = tmp_dir("run-tips");
    let mut store = Store::open_cold(&dir, 4).unwrap();
    let policy = PowPolicy::new(
        PolicyEngine::new(false),
        AuditPool::with_threads(pool_size(2), Arc::new(ZeroHasher)).expect("audit pool builds"),
        Arc::new(NoopHook),
    )
    .unwrap();
    let fetcher = StubFetcher::new(chain, poison);
    let mut driver =
        SyncDriver::with_fetcher(MAINNET, policy, fetcher.clone(), build_chain(0)[0].hash());
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(driver.run(
            &mut store,
            &endpoints(),
            &tips,
            &RunRequest {
                cps_override: Some(&table),
                mode: SyncMode::Base(4),
                resume_from: None,
                deadline: None,
            },
        ));
    (result, fetcher, dir)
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
    // The head peer (10.1.0.1:10226 — fastest first, P4-G-F3 decision 1)
    // serves the first segment-completing batch and ends it at a hash that
    // misses the checkpoint row: ban + refetch from a different peer.
    let poison = Poison {
        bad_end: HashSet::from(["10.1.0.1:10226".to_string()]),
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
        BTreeMap::from([("10.1.0.1:10226".to_string(), BadData::MalformedMessage)]),
        "the misbehaving peer is banned"
    );

    let calls = fetcher.calls();
    let refetch = calls
        .iter()
        .filter(|(_who, start, _)| *start == 5)
        .map(|(who, _, _)| who.as_str())
        .collect::<Vec<_>>();
    assert!(
        refetch.contains(&"10.1.0.1:10226") && refetch.iter().any(|w| *w != "10.1.0.1:10226"),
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
    // Both of the first two peers in the fast-first order serve a batch
    // whose second header breaks linkage; both are banned and the batches
    // are discarded whole — the clean third peer's copy is what lands.
    let poison = Poison {
        bad_link: HashSet::from(["10.1.0.1:10226".to_string(), "10.2.0.1:10226".to_string()]),
        ..Default::default()
    };
    let (report, _fetcher, dir) = run_sync(poison);

    assert!(report.decision.synced, "the run still completes");
    let bans = ban_endpoints(&report);
    assert_eq!(
        bans.get("10.1.0.1:10226"),
        Some(&BadData::MalformedMessage),
        "first corrupt server banned"
    );
    assert_eq!(
        bans.get("10.2.0.1:10226"),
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

// --------------------------- P6-F014a-F1: mid-segment failure, rollback, end

/// Synthetic checkpoint table at `heights` (plus the five Core rows
/// `CheckpointTable::load` requires), hashed from `good`.
fn cp_table(good: &[BlockHeader], heights: &[u64]) -> CheckpointTable {
    let mut entries: Vec<Checkpoint> = heights
        .iter()
        .map(|&h| checkpoint(h, &good[h as usize]))
        .collect();
    entries.extend_from_slice(CORE_CPS);
    entries.sort_by_key(|c| c.height);
    CheckpointTable::load(&entries).expect("checkpoint table loads")
}

/// P6-F014a-F1 rig: the `good` chain under `table`; the listed peers serve
/// the same `fork` (its tail misses a segment checkpoint), everyone else
/// serves the genuine chain. One base-mode run; returns the raw result,
/// the fetcher (call log) and the driver (persisted bans survive an `Err`).
fn run_fork_rig(
    good: &[BlockHeader],
    fork: &[BlockHeader],
    fork_peers: &[&str],
    table: &CheckpointTable,
    deadline: Option<std::time::Instant>,
) -> (
    Result<rl_spv::sync::SyncReport, rl_spv::sync::SyncError>,
    StubFetcher,
    rl_spv::sync::SyncDriver<StubFetcher>,
    std::path::PathBuf,
) {
    let dir = tmp_dir("fork-rig");
    let mut store = Store::open_cold(&dir, 4).unwrap();
    let policy = PowPolicy::new(
        PolicyEngine::new(false),
        AuditPool::with_threads(pool_size(2), Arc::new(ZeroHasher)).expect("audit pool builds"),
        Arc::new(NoopHook),
    )
    .unwrap();
    let mut fetcher = StubFetcher::new(good.to_vec(), Poison::default());
    for p in fork_peers {
        fetcher = fetcher.serving(p, fork.to_vec());
    }
    let mut driver = SyncDriver::with_fetcher(MAINNET, policy, fetcher.clone(), good[0].hash());
    let tip = good.len() as u64 - 1;
    let tips = PEERS
        .iter()
        .map(|p| PeerTip {
            endpoint: ep(p),
            height: tip,
        })
        .collect::<Vec<_>>();
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(driver.run(
            &mut store,
            &endpoints(),
            &tips,
            &RunRequest {
                cps_override: Some(table),
                mode: SyncMode::Base(4),
                resume_from: None,
                deadline,
            },
        ));
    (result, fetcher, driver, dir)
}

/// P6-F014a-R finding 1, as a regression test: 5,004-header chain,
/// checkpoints [4, 2504, 5004] — segment 0 = h5..h2504 is two batches
/// (2000 + 500). The head peer serves segment 0 as a valid fork whose tail
/// h2504 misses the checkpoint: batch 1 lands in the store before batch 2
/// fails the end-hash check. The refetch must roll the stored part back
/// below the segment start and resync from a clean peer — p2 and p3 are
/// never banned, and the stored bytes equal a run with clean peers only.
#[test]
fn mid_segment_bad_batch_rolls_back_the_stored_prefix_and_syncs_to_the_tip() {
    const TIPF: u64 = 5004;
    let good = build_chain_pow(TIPF);
    let fork = fork_after(&good, 2504);
    let table = cp_table(&good, &[4, 2504, 5004]);

    let (result, fetcher, _driver, dir) = run_fork_rig(&good, &fork, &[PEERS[0]], &table, None);
    let report = result.expect("the run completes after the refetch");
    assert!(
        report.decision.synced,
        "synced after the bad batch is rolled back"
    );
    assert_eq!(report.progress.height, TIPF, "the run reaches the tip");

    let bans = ban_endpoints(&report);
    assert_eq!(
        bans,
        BTreeMap::from([(PEERS[0].to_string(), BadData::MalformedMessage)]),
        "only the fork server is persisted banned — p2/p3 stay clean"
    );

    let calls = fetcher.calls();
    let refetch = calls
        .iter()
        .filter(|(_, start, _)| *start == 5)
        .map(|(who, _, _)| who.as_str())
        .collect::<Vec<_>>();
    assert!(
        refetch.iter().any(|w| *w != PEERS[0]),
        "segment 0 was refetched from a clean peer: {calls:?}"
    );

    // The stored bytes equal a run with clean peers only.
    let (clean, _fetcher, _driver, dir_clean) = run_fork_rig(&good, &fork, &[], &table, None);
    clean.expect("the clean-peers-only run completes");
    let mut s = reopened(&dir);
    let mut sc = reopened(&dir_clean);
    for h in 4..=TIPF {
        assert_eq!(
            s.read_header(h).unwrap().hash(),
            good[h as usize].hash(),
            "height {h} holds the genuine header (no fork bytes survived)"
        );
        assert_eq!(
            s.read_header(h).unwrap().hash(),
            sc.read_header(h).unwrap().hash(),
            "height {h} matches the clean-peers-only run"
        );
    }
}

/// The same failure one batch deeper: segment 0 = h5..h4006 is three
/// batches (2000 + 2000 + 2); the fork's flipped nonce sits at h4004,
/// the second batch's tail (the sync-time PoW window checks it; an
/// earlier flip would sit below the window and be the audit's job).
/// Batch 1 is stored, batch 2 fails the tip-window PoW gate mid-segment
/// (not on an end-hash check — 4,004 is not a checkpoint), batch 3 was
/// never reached: the stored batch rolls back, the segment is refetched
/// whole from a clean peer, and the run still finishes. (The tip stays
/// under the first embedded Mainnet checkpoint (5,145): a segment
/// ending at one of those rows must serve bytes that hash to the REAL
/// mainnet header, which a synthetic chain cannot do.)
#[test]
fn three_batch_segment_with_bad_second_batch_rolls_back_and_syncs_to_the_tip() {
    const TIPB: u64 = 4006;
    let good = build_chain_pow(TIPB);
    let fork = fork_after(&good, 4004);
    let table = cp_table(&good, &[4, 4006]);

    let (result, fetcher, _driver, dir) = run_fork_rig(&good, &fork, &[PEERS[0]], &table, None);
    let report = result.expect("the run completes after the refetch");
    assert!(
        report.decision.synced,
        "synced after the two-batch rollback"
    );
    assert_eq!(report.progress.height, TIPB, "the run reaches the tip");

    let bans = ban_endpoints(&report);
    assert_eq!(
        bans,
        BTreeMap::from([(PEERS[0].to_string(), BadData::MalformedMessage)]),
        "only the fork server is persisted banned — p2/p3 stay clean"
    );

    let calls = fetcher.calls();
    let refetch = calls
        .iter()
        .filter(|(_, start, _)| *start == 5)
        .map(|(who, _, _)| who.as_str())
        .collect::<Vec<_>>();
    assert!(
        refetch.iter().any(|w| *w != PEERS[0]),
        "segment 0 was refetched from a clean peer: {calls:?}"
    );

    // The stored bytes equal a run with clean peers only.
    let (clean, _fetcher, _driver, dir_clean) = run_fork_rig(&good, &fork, &[], &table, None);
    clean.expect("the clean-peers-only run completes");
    let mut s = reopened(&dir);
    let mut sc = reopened(&dir_clean);
    for h in 4..=TIPB {
        assert_eq!(
            s.read_header(h).unwrap().hash(),
            good[h as usize].hash(),
            "height {h} holds the genuine header (no fork bytes survived)"
        );
        assert_eq!(
            s.read_header(h).unwrap().hash(),
            sc.read_header(h).unwrap().hash(),
            "height {h} matches the clean-peers-only run"
        );
    }
}

/// The refetch appends the rolled-back segment into the SAME open store:
/// after `truncate_below`, the appends must write the fresh bytes at the
/// rolled-back tip — reopen and compare (links intact).
#[test]
fn append_after_truncate_below_in_one_open_store_writes_the_refetched_bytes() {
    let good = build_chain(TIP);
    let fork = fork_after(&good, 6);
    let dir = tmp_dir("truncate-append");
    let mut store = Store::open_cold(&dir, 4).unwrap();
    store.append(&good[4]).unwrap(); // the base record (cold start writes it)
    // The failed segment's stored prefix: fork h5..h8.
    for h in 5..=8 {
        store.append(&fork[h as usize]).unwrap();
    }
    assert_eq!(store.dat.tip_height(), Some(8));
    // Roll the store back below the segment start (5), then append the
    // genuine chain again in the same open store.
    let tip = store
        .truncate_below(5)
        .expect("truncate returns the new tip");
    assert_eq!(tip, 4);
    for h in 5..=TIP {
        store.append(&good[h as usize]).unwrap();
    }
    store.close().unwrap();
    let mut s = reopened(&dir);
    s.check_links().expect("the relinked records verify");
    assert_eq!(s.dat.tip_height(), Some(TIP));
    for h in 4..=TIP {
        assert_eq!(
            s.read_header(h).unwrap().hash(),
            good[h as usize].hash(),
            "height {h} holds the refetched (genuine) header, not the fork bytes"
        );
    }
}

/// Every peer serves the bad segment: each failure bans one peer, and when
/// no non-banned peer is left for the segment the run ends in that pass
/// with the existing no-segment error — never a spin. The deadline is a
/// tripwire: a regression that spins hits it (`Deadline`) instead of
/// hanging the suite.
#[test]
fn every_peer_serving_the_bad_segment_ends_the_run_typed_not_on_a_timeout() {
    const TIPF: u64 = 5004;
    let good = build_chain_pow(TIPF);
    let fork = fork_after(&good, 2504);
    let table = cp_table(&good, &[4, 2504, 5004]);

    let (result, _fetcher, driver, _dir) = run_fork_rig(
        &good,
        &fork,
        &[PEERS[0], PEERS[1], PEERS[2]],
        &table,
        Some(Instant::now() + std::time::Duration::from_secs(10)),
    );
    match result {
        Err(SyncError::NoSegment { expected }) => {
            assert_eq!(
                expected,
                TIPF.to_string(),
                "the no-segment error names the target"
            );
        }
        other => panic!("expected NoSegment once every peer is banned, got {other:?}"),
    }
    let banned: BTreeSet<String> = driver
        .bans()
        .entries()
        .iter()
        .map(|b| format!("{}:{}", b.endpoint.host, b.endpoint.port))
        .collect();
    let all = PEERS.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>();
    assert_eq!(banned, all, "every server of the bad segment is banned");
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
fn tip_agreement_fourth_peer_one_ahead_in_band_is_agreement() {
    // P4F-10 (Fable F018): a peer one ahead inside the ±2 band is
    // block propagation, not disagreement — the pre-P4F-10 unanimity rule
    // let it block "synced" forever; the eligible-band rule does not.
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
        }, // in band — agrees
    ];
    let d = a.decide(&tips, 100);
    assert!(
        d.synced,
        "a peer one ahead in band does not block agreement"
    );
    assert_eq!(
        d.target, 100,
        "quorum target: 100 has two /16s, 101 only one"
    );
    assert!(d.warnings.is_empty(), "no warning for in-band propagation");
    assert_eq!(d.extra_fetch_peers, 0);
    assert_eq!(
        d.demoted,
        vec![ep("10.3.0.1:10226")],
        "the lone higher announcer is demoted to the back of the run"
    );
}

#[test]
fn tip_agreement_leading_peer_beyond_the_band_dissents() {
    // Fable F018's case B: [t, t, t, t+5]. The t+5 peer leads the ±2 band
    // by more than 2: disagreement — warn, keep the quorum target (100),
    // fetch from 2 more peers, demote the outlier.
    let a = TipAgreement::default();
    let tips = vec![
        PeerTip {
            endpoint: ep("10.1.0.1:10226"),
            height: 100,
        },
        PeerTip {
            endpoint: ep("10.2.0.1:10226"),
            height: 100,
        },
        PeerTip {
            endpoint: ep("10.3.0.1:10226"),
            height: 100,
        },
        PeerTip {
            endpoint: ep("10.4.0.1:10226"),
            height: 105,
        }, // leads the band by 5
    ];
    let d = a.decide(&tips, 100);
    assert!(
        !d.synced,
        "a leading outlier beyond the band breaks agreement"
    );
    assert_eq!(d.target, 100, "quorum target — the outlier is ignored");
    assert!(
        d.warnings.iter().any(|w| w.contains("tip disagreement")),
        "the disagreement is reported: {:?}",
        d.warnings
    );
    assert_eq!(d.extra_fetch_peers, 2, "fetch headers from 2 more peers");
    assert_eq!(
        d.demoted,
        vec![ep("10.4.0.1:10226")],
        "the dissenting peer is demoted for the run"
    );
}

#[test]
fn tip_agreement_stale_peer_does_not_block_sync() {
    // Fable F018's case A: [t, t, t, t-1]. A peer one behind is inside the
    // band — it counts toward agreement instead of blocking it.
    let a = TipAgreement::default();
    let tips = vec![
        PeerTip {
            endpoint: ep("10.1.0.1:10226"),
            height: 100,
        },
        PeerTip {
            endpoint: ep("10.2.0.1:10226"),
            height: 100,
        },
        PeerTip {
            endpoint: ep("10.3.0.1:10226"),
            height: 100,
        },
        PeerTip {
            endpoint: ep("10.4.0.1:10226"),
            height: 99,
        }, // stale but in band
    ];
    let d = a.decide(&tips, 100);
    assert!(d.synced, "a peer one behind does not block agreement");
    assert_eq!(d.target, 100);
    assert_eq!(d.extra_fetch_peers, 0);
    assert!(d.warnings.is_empty());
    assert!(d.demoted.is_empty(), "no peer is above the target");
}

#[test]
fn tip_agreement_quorum_target_ignores_lone_inflated_outlier() {
    // Fable F015's stub in pure-decide form: tips (tip, tip, tip+500).
    // The target must be the tip — two peers on distinct /16s — not the
    // inflated announcement, and the liar is demoted.
    let a = TipAgreement::default();
    let tips = vec![
        PeerTip {
            endpoint: ep("10.1.0.1:10226"),
            height: 100,
        },
        PeerTip {
            endpoint: ep("10.2.0.1:10226"),
            height: 100,
        },
        PeerTip {
            endpoint: ep("10.3.0.1:10226"),
            height: 600,
        }, // inflated starting_height
    ];
    let d = a.decide(&tips, 100);
    assert_eq!(d.target, 100, "the quorum target, not the max");
    assert_eq!(
        d.demoted,
        vec![ep("10.3.0.1:10226")],
        "the liar is demoted for the run"
    );
    assert!(!d.synced, "a leading outlier ⇒ not synced");
}

#[test]
fn tip_agreement_median_fallback_when_no_quorum() {
    // Two peers on distinct /16s announcing different heights: no height
    // has a quorum, so the target falls back to the median (lower
    // middle) — a lone inflated announcement cannot pull it up.
    let a = TipAgreement::default();
    let d = a.decide(
        &[
            PeerTip {
                endpoint: ep("10.1.0.1:10226"),
                height: 100,
            },
            PeerTip {
                endpoint: ep("10.2.0.1:10226"),
                height: 500,
            },
        ],
        100,
    );
    assert_eq!(d.target, 100, "median (lower middle), not the outlier");
    assert_eq!(d.demoted, vec![ep("10.2.0.1:10226")]);
}

// ------------------------------------- driver runs against lying announcers

#[test]
fn one_peer_announcing_tip_plus_500_cannot_break_header_sync() {
    // Fable F015's stub, driven: three peers announce (TIP, TIP, TIP+500)
    // and all serve only the real chain (the third's height is an
    // unauthenticated `starting_height`). Pre-P4F-10 the target was the
    // max → empty replies at TIP → stalls → `Err(NoSegment)`. Now the
    // quorum target is TIP, the liar is demoted, and the run reaches the
    // real tip: `Ok` with `progress.height == tip`.
    let tips = vec![
        PeerTip {
            endpoint: ep("10.1.0.1:10226"),
            height: TIP,
        },
        PeerTip {
            endpoint: ep("10.2.0.1:10226"),
            height: TIP,
        },
        PeerTip {
            endpoint: ep("10.3.0.1:10226"),
            height: TIP + 500,
        },
    ];
    let (result, _fetcher, dir) = run_sync_with_tips(Poison::default(), tips);
    let report = result.expect("the run reaches the real tip (used to be Err(NoSegment))");
    assert_eq!(report.progress.height, TIP);
    assert_eq!(
        report.decision.target, TIP,
        "the quorum target — the inflated announcement is ignored"
    );
    assert_eq!(
        report.decision.demoted,
        vec![ep("10.3.0.1:10226")],
        "the liar stays demoted for the run"
    );
    let store = reopened(&dir);
    assert_eq!(store.dat.tip_height(), Some(TIP));
}

#[test]
fn a_full_rotation_of_empty_replies_at_the_tip_means_synced() {
    // Fable F015/F019: every peer announces TIP+500 (distinct /16s, so it
    // is the quorum target) but serves nothing beyond TIP. A full
    // rotation of empty replies at the same cursor means the network is AT
    // the tip — the target is lowered to the local tip and the run ends
    // normally instead of burning stalls into `NoSegment`.
    let tips = vec![
        PeerTip {
            endpoint: ep("10.1.0.1:10226"),
            height: TIP + 500,
        },
        PeerTip {
            endpoint: ep("10.2.0.1:10226"),
            height: TIP + 500,
        },
        PeerTip {
            endpoint: ep("10.3.0.1:10226"),
            height: TIP + 500,
        },
    ];
    let (result, fetcher, dir) = run_sync_with_tips(Poison::default(), tips);
    let report = result.expect("at-tip detection ends the run normally");
    assert_eq!(
        report.progress.height, TIP,
        "no invented headers past the real tip"
    );
    // The empty replies were served at the same cursor (TIP+1): no batch
    // past it ever landed.
    let calls = fetcher.calls();
    assert!(
        !calls.iter().any(|(_who, start, n)| *start > TIP && *n > 0),
        "no non-empty reply above the tip: {calls:?}"
    );
    let store = reopened(&dir);
    assert_eq!(store.dat.tip_height(), Some(TIP));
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
    )
    .unwrap();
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

// --------------------------------------------- audit failure (A5-1-ER F3)

/// Test params for the audit rig: the newest "checkpoint" is the fixture
/// base (4) and the tip window shrinks to 4, so the fixture chain straddles
/// the class split — heights ≤ TIP−4 sit in the **Audit** class
/// (post-checkpoint, outside the window; full PoW in the background pool)
/// while 9..=TIP sit in the **TipWindow** (full PoW synchronously at the
/// gate). MAINNET's difficulty constants (powLimit) are unchanged.
fn audit_params() -> NetworkParams {
    NetworkParams {
        newest_checkpoint_height: 4,
        tip_window: 4,
        ..MAINNET
    }
}

/// Synthetic table with a single fixture checkpoint at 4 (plus the five
/// Core rows `CheckpointTable::load` requires). No checkpoint between the
/// fork point (6) and the target — the shape of the sparse mainnet table,
/// where a fork between two checkpoints is invisible to the segment
/// end-hash check and only the background audit catches it.
fn cps4(chain: &[BlockHeader]) -> CheckpointTable {
    let mut entries = vec![checkpoint(4, &chain[4])];
    entries.extend_from_slice(CORE_CPS);
    entries.sort_by_key(|c| c.height);
    CheckpointTable::load(&entries).expect("synthetic checkpoint table loads")
}

/// The bad peer's chain: identical to `good` up to `fork_at`, then one
/// flipped nonce (the header that fails GhostRider PoW in the audit pool),
/// with every later header re-linked over the fork — a coherent fork that
/// passes linkage and nBits, whose tail clears the synchronous gate (the
/// stub hasher passes it), and whose fork header fails in the background.
fn fork_after(good: &[BlockHeader], fork_at: u64) -> Vec<BlockHeader> {
    let mut out = good.to_vec();
    out[fork_at as usize].nonce += 1;
    for h in (fork_at + 1)..(good.len() as u64) {
        let mut hdr = good[h as usize];
        hdr.prev_block = out[(h - 1) as usize].hash();
        out[h as usize] = hdr;
    }
    out
}

/// A [`PowHasher`] for the audit rig: every header hashes to zero (passes
/// PoW at `powLimit`) except the one failing preimage, which hashes to the
/// all-ones value — the maximum U256, above every target.
#[derive(Debug, Clone, Copy)]
struct ForkFailHasher {
    fail: [u8; 80],
}

impl PowHasher for ForkFailHasher {
    fn pow_hash(&self, header: &[u8; 80]) -> [u8; 32] {
        if *header == self.fail {
            [0xff; 32]
        } else {
            [0u8; 32]
        }
    }
}

/// A [`PeerBanHook`] that records the bans the policy fires (audit-pool
/// failures go through this seam; the driver's report only carries
/// sync-gate bans).
#[derive(Default)]
struct RecordingHook {
    bans: Arc<Mutex<Vec<(String, u64)>>>,
}

impl PeerBanHook for RecordingHook {
    fn ban(&self, peer: &str, height: u64) {
        self.bans.lock().unwrap().push((peer.to_string(), height));
    }
}

const PEERS_AUDIT: [&str; 4] = [
    "10.1.0.1:10226",
    "10.2.0.1:10226", // serves the bad fork
    "10.3.0.1:10226",
    "10.4.0.1:10226",
];

fn endpoints_of(list: &[&str]) -> Vec<Endpoint> {
    list.iter().map(|p| ep(p)).collect()
}

fn tips_of(list: &[&str]) -> Vec<PeerTip> {
    list.iter()
        .map(|p| PeerTip {
            endpoint: ep(p),
            height: TIP,
        })
        .collect()
}

/// F3: an Audit-class header that fails GhostRider PoW in the background
/// pool must not poison the store — the driver rolls the store back below
/// it, the pass ends not-synced, and the next pass refetches the range from
/// a peer that was not banned.
#[test]
fn audit_failure_drops_the_branch_and_the_next_pass_refetches() {
    let good = build_chain(TIP);
    let fork = fork_after(&good, 6);
    let fail_bytes = header_bytes(&fork[6]).expect("fork header serializes");
    let dir = tmp_dir("audit-fail");
    let table = cps4(&good);
    let params = audit_params();
    let hook = Arc::new(RecordingHook::default());
    let policy = PowPolicy::new(
        PolicyEngine::new(false),
        AuditPool::with_threads(pool_size(2), Arc::new(ForkFailHasher { fail: fail_bytes }))
            .expect("audit pool builds"),
        hook.clone(),
    )
    .unwrap();
    let fetcher = StubFetcher::new(good.clone(), Poison::default()).serving("10.1.0.1:10226", fork);
    let genesis = good[0].hash();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // Pass 1 (fresh store): the head peer 10.1 serves the cold-start base
    // and the first segment (fastest first, P4-G-F3) — the bad peer serves
    // its fork. The fork passes linkage and nBits and clears the synchronous
    // gate (its tail is TipWindow class); its fork header (6) is Audit class
    // and fails in the background pool.
    let mut store = Store::open_cold(&dir, 4).unwrap();
    let mut driver = SyncDriver::with_fetcher(params, policy, fetcher, genesis)
        .with_drain_floor(std::time::Duration::from_secs(5));
    let report = rt
        .block_on(driver.run(
            &mut store,
            &endpoints_of(&PEERS_AUDIT),
            &tips_of(&PEERS_AUDIT),
            &RunRequest {
                cps_override: Some(&table),
                mode: SyncMode::Base(4),
                resume_from: None,
                deadline: None,
            },
        ))
        .expect("pass 1 completes");

    assert!(
        !report.decision.synced,
        "the pass ends not-synced so the next pass refetches"
    );
    assert_eq!(report.progress.phase, SyncPhase::AuditDrain);
    assert!(
        report.bans.entries().is_empty(),
        "no sync-gate ban: the fork cleared the gate"
    );
    assert_eq!(
        *hook.bans.lock().unwrap(),
        vec![("10.1.0.1:10226".to_string(), 6)],
        "the policy banned the serving peer for the failed height"
    );

    // The store was rolled back below the failed height: reopened, the bad
    // height is unreadable and the prefix is intact.
    let mut store = reopened(&dir);
    assert_eq!(
        store.dat.tip_height(),
        Some(5),
        "tip sits just below the failed height"
    );
    assert!(
        store.read_header(6).is_none(),
        "the bad height is not readable"
    );
    assert_eq!(
        store.read_header(5).unwrap().hash(),
        good[5].hash(),
        "prefix intact"
    );

    // Pass 2 (wallet re-run): the banned peer is out of the handshake pool,
    // the run resumes from the stored tip, and a good peer's chain replaces
    // the dropped range.
    let good_peers = ["10.2.0.1:10226", "10.3.0.1:10226", "10.4.0.1:10226"];
    let report = rt
        .block_on(driver.run(
            &mut store,
            &endpoints_of(&good_peers),
            &tips_of(&good_peers),
            &RunRequest {
                cps_override: Some(&table),
                mode: SyncMode::Base(4),
                resume_from: Some(5),
                deadline: None,
            },
        ))
        .expect("pass 2 completes");

    assert!(
        report.decision.synced,
        "pass 2 reaches agreement at the tip"
    );
    assert_eq!(report.decision.consensus, Some(TIP));
    assert!(report.progress.is_synced());
    assert_eq!(
        hook.bans.lock().unwrap().len(),
        1,
        "no new bans on the clean pass"
    );

    let mut store = reopened(&dir);
    assert_eq!(store.dat.tip_height(), Some(TIP));
    for h in 4..=TIP {
        assert_eq!(
            store.read_header(h).unwrap().hash(),
            good[h as usize].hash(),
            "height {h} holds the genuine header (a good peer's chain replaced the fork)"
        );
    }
}

/// F3 (negative): a run whose Audit class passes PoW never truncates.
#[test]
fn audit_without_failures_never_truncates() {
    let good = build_chain(TIP);
    let dir = tmp_dir("audit-clean");
    let table = cps4(&good);
    let params = audit_params();
    let hook = Arc::new(RecordingHook::default());
    // ZeroHasher: every audited header passes (the failing preimage is
    // never served) — the pool still runs the whole Audit class.
    let policy = PowPolicy::new(
        PolicyEngine::new(false),
        AuditPool::with_threads(pool_size(2), Arc::new(ZeroHasher)).expect("audit pool builds"),
        hook.clone(),
    )
    .unwrap();
    let fetcher = StubFetcher::new(good.clone(), Poison::default());
    let mut store = Store::open_cold(&dir, 4).unwrap();
    let mut driver = SyncDriver::with_fetcher(params, policy, fetcher, good[0].hash());
    let report = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(driver.run(
            &mut store,
            &endpoints_of(&PEERS_AUDIT),
            &tips_of(&PEERS_AUDIT),
            &RunRequest {
                cps_override: Some(&table),
                mode: SyncMode::Base(4),
                resume_from: None,
                deadline: None,
            },
        ))
        .expect("run completes");

    assert!(report.decision.synced, "a clean audit reaches the tip");
    assert_eq!(report.decision.consensus, Some(TIP));
    assert!(
        hook.bans.lock().unwrap().is_empty(),
        "clean audit => no bans"
    );

    let mut store = reopened(&dir);
    assert_eq!(
        store.dat.tip_height(),
        Some(TIP),
        "no truncate on a clean audit"
    );
    assert_eq!(
        store.read_header(TIP).unwrap().hash(),
        good[TIP as usize].hash(),
        "tip landed"
    );
}

/// F3 (store level): the deliberate truncate rolls back below the failed
/// height, clamps at the base record, and what a reopen recovers is the
/// truncated size (crash-safety: the file length encodes the tip).
#[test]
fn truncate_below_never_drops_the_base_record() {
    let dir = tmp_dir("truncate-base");
    let chain = build_chain(7);
    let mut store = Store::open_cold(&dir, 4).unwrap();
    for h in 4..=7 {
        store.append(&chain[h as usize]).unwrap();
    }
    assert_eq!(
        store.truncate_below(6),
        Some(5),
        "roll back below the failed height"
    );
    assert_eq!(store.dat.tip_height(), Some(5));

    // A requested roll-back below the base clamps to the base record, and a
    // failure at the base itself keeps the base too.
    assert_eq!(store.truncate_below(3), Some(4), "never below the base");
    assert_eq!(store.truncate_below(4), Some(4));

    // Close flushes the truncated size to disk; the reopen recovers it.
    store.close().unwrap();
    let mut store = reopened(&dir);
    assert_eq!(store.dat.tip_height(), Some(4));
    assert_eq!(
        store.read_header(4).unwrap().hash(),
        chain[4].hash(),
        "base record survives"
    );
    assert!(
        store.read_header(5).is_none(),
        "dropped height is gone after reopen"
    );

    // An empty store truncates to nothing.
    let dir2 = tmp_dir("truncate-empty");
    let mut empty = Store::open_cold(&dir2, 100).unwrap();
    assert_eq!(empty.truncate_below(50), None);
    assert_eq!(empty.dat.tip_height(), None);
}

// --------------------------------------------------------------------------
// P2-A4-F (operator follow-up to A5-1-F cmt 307): audit id monotonicity
// across driver runs
// --------------------------------------------------------------------------

/// The AuditPool lives as long as the driver, but `run_inner` used to
/// restart its audit id sequence at 0 on every pass. The pool's
/// idempotent re-enqueue guard then silently dropped the second pass's
/// first batch (its id 0 collides with a settled id), so that batch's
/// audit-class headers were never background-verified. The sequence must
/// be monotone across runs: each pass starts at the pool's next free id,
/// and this test proves the second pass's first audit batch really
/// reaches the pool.
#[test]
fn second_pass_first_audit_batch_reaches_the_pool() {
    let good = build_chain(TIP);
    let fork = fork_after(&good, 6);
    let fail_bytes = header_bytes(&fork[6]).expect("fork header serializes");
    let dir = tmp_dir("audit-seq");
    let table = cps4(&good);
    let params = audit_params();

    let hook = Arc::new(RecordingHook::default());
    let policy = PowPolicy::new(
        PolicyEngine::new(false),
        AuditPool::with_threads(pool_size(2), Arc::new(ForkFailHasher { fail: fail_bytes }))
            .expect("audit pool builds"),
        hook.clone(),
    )
    .expect("tip pool builds");
    let fetcher = StubFetcher::new(good.clone(), Poison::default()).serving("10.1.0.1:10226", fork);
    let genesis = good[0].hash();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // Pass 1 (fresh store): the head peer 10.1 serves the cold-start base
    // and the first segment (fastest first, P4-G-F3) — the fork clears the
    // gate, the fork header (6) is audit-class and fails in the pool; the
    // store rolls back to 5 and the pass ends not-synced.
    let mut store = Store::open_cold(&dir, 4).unwrap();
    let mut driver = SyncDriver::with_fetcher(params, policy, fetcher, genesis)
        .with_drain_floor(std::time::Duration::from_secs(5));
    let report = rt
        .block_on(driver.run(
            &mut store,
            &endpoints_of(&PEERS_AUDIT),
            &tips_of(&PEERS_AUDIT),
            &RunRequest {
                cps_override: Some(&table),
                mode: SyncMode::Base(4),
                resume_from: None,
                deadline: None,
            },
        ))
        .expect("pass 1 completes");
    assert!(
        !report.decision.synced,
        "the pass ends not-synced so the next pass refetches"
    );

    // Pass 1's audit batches settled — the next id sits one past them.
    let next_after_pass1 = driver.policy().next_audit_id();
    assert!(
        next_after_pass1 > 0,
        "pass 1 enqueued audit batches (ids 0..{})",
        next_after_pass1 - 1
    );

    let mut store = reopened(&dir);
    assert_eq!(
        store.dat.tip_height(),
        Some(5),
        "tip sits just below the failed height"
    );

    // Pass 2 (wallet re-run): resumes from the stored tip and refetches
    // the dropped range from a good peer (the banned head peer 10.1 is out
    // of the handshake pool).
    let good_peers = ["10.2.0.1:10226", "10.3.0.1:10226", "10.4.0.1:10226"];
    let report = rt
        .block_on(driver.run(
            &mut store,
            &endpoints_of(&good_peers),
            &tips_of(&good_peers),
            &RunRequest {
                cps_override: Some(&table),
                mode: SyncMode::Base(4),
                resume_from: Some(5),
                deadline: None,
            },
        ))
        .expect("pass 2 completes");
    assert!(
        report.decision.synced,
        "pass 2 reaches agreement at the tip"
    );

    // The observation: the pool's next free id moved past pass 1's — the
    // second pass's batch was accepted. Pre-fix it reused id 0 and was
    // dropped by the settled-id guard, leaving the next id unchanged and
    // the audit-class headers unverified.
    let next_after_pass2 = driver.policy().next_audit_id();
    assert!(
        next_after_pass2 > next_after_pass1,
        "pass 2's first audit batch reached the pool (next id {} -> {}; pre-fix the reuse of id 0 was silently dropped)",
        next_after_pass1,
        next_after_pass2
    );
}

// --------------------------------------------------------------------------
// P3-H2 (Fable F15, part 1): every post-checkpoint header is audited
// --------------------------------------------------------------------------

/// Fixture-chain tip for the full-batch tests: one `getheaders` reply of
/// 2,000 headers (Core's MAX_HEADERS_RESULTS) at base 4.
const TIP2K: u64 = 2004;

fn tips2k() -> Vec<PeerTip> {
    PEERS_AUDIT
        .iter()
        .map(|p| PeerTip {
            endpoint: ep(p),
            height: TIP2K,
        })
        .collect()
}

/// P3-H2 (Fable F15, part 1): the driver used to keep only the last 61
/// Audit-class headers of each batch — `validate_batch` drained the queue
/// past 61 — so in a full 2,000-header batch ~1,940 post-checkpoint headers
/// were never PoW-checked and their claimed chainwork was forgeable. Now
/// every Audit-class header is queued and the drain waits for the whole
/// class: with `tip_window: 0` every batch header is Audit class and every
/// `pow_hash` call is a background call, so the counted preimage set must
/// be exactly the Audit class the policy computes — no header left behind,
/// no extra calls.
#[test]
fn full_batch_of_two_thousand_is_background_audited_wholesale() {
    let good = build_chain_pow(TIP2K);
    let dir = tmp_dir("audit-2k");
    let table = cps4(&good);
    let params = NetworkParams {
        newest_checkpoint_height: 4,
        tip_window: 0,
        ..MAINNET
    };

    // The class split the driver will compute for this run (announced tip
    // = TIP2K, zero window → every post-checkpoint header is Audit).
    let engine = PolicyEngine::new(false);
    let expected: HashSet<[u8; 80]> = (5..=TIP2K)
        .filter(|&h| {
            let prior = [HeaderMeta {
                height: h - 1,
                time: good[(h - 1) as usize].time,
                bits: good[(h - 1) as usize].bits,
            }];
            engine.classify(&SyncContext {
                params: &params,
                prior: &prior,
                tip_height: TIP2K,
            }) == HeaderClass::Audit
        })
        .map(|h| header_bytes(&good[h as usize]).expect("header serializes"))
        .collect();
    assert_eq!(
        expected.len(),
        TIP2K as usize - 4,
        "zero window: the whole batch is Audit class"
    );

    let counting = Arc::new(CountingHasher::default());
    let hook = Arc::new(RecordingHook::default());
    let policy = PowPolicy::new(
        PolicyEngine::new(false),
        AuditPool::with_threads(pool_size(2), counting.clone()).expect("audit pool builds"),
        hook.clone(),
    )
    .unwrap();
    let fetcher = StubFetcher::new(good.clone(), Poison::default());
    let mut store = Store::open_cold(&dir, 4).unwrap();
    let mut driver = SyncDriver::with_fetcher(params, policy, fetcher, good[0].hash())
        .with_drain_floor(std::time::Duration::from_secs(5));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let report = rt
        .block_on(driver.run(
            &mut store,
            &endpoints_of(&PEERS_AUDIT),
            &tips2k(),
            &RunRequest {
                cps_override: Some(&table),
                mode: SyncMode::Base(4),
                resume_from: None,
                deadline: None,
            },
        ))
        .expect("the full batch must sync");

    assert!(report.decision.synced, "the full batch reaches the tip");
    assert_eq!(report.decision.consensus, Some(TIP2K));

    // The drain's summary: every batch header queued, all of them passed,
    // nothing unfinished (before the fix only 61 were even queued).
    assert_eq!(report.audit.queued, TIP2K - 4, "every batch header queued");
    assert_eq!(report.audit.failed, 0);
    assert_eq!(report.audit.passed, expected.len() as u64);
    assert_eq!(report.audit.unfinished, 0);
    assert_eq!(report.audit.lowest_unfinished, None);

    // And the pool hashed exactly the Audit-class preimage set — the hole
    // is gone, not just the log line.
    assert_eq!(*counting.seen.lock().unwrap(), expected);
    assert!(hook.bans.lock().unwrap().is_empty(), "nothing banned");

    // The store holds the whole batch.
    assert_eq!(reopened(&dir).dat.tip_height(), Some(TIP2K));
}

/// P3-H2: a bad-PoW header deep inside a full 2,000-header batch (height
/// 1,000) is caught by the background drain, bans the serving peer, and
/// rolls the store back below it — F3's semantics at batch scale. With
/// `tip_window: 0` the fork header is Audit class (past the synchronous
/// gate, like any post-checkpoint header), so only the background pass
/// catches it.
#[test]
fn bad_pow_mid_batch_fails_the_run_and_rolls_back_below_it() {
    let good = build_chain_pow(TIP2K);
    let fork = fork_after(&good, 1000);
    let fail_bytes = header_bytes(&fork[1000]).expect("fork header serializes");
    let dir = tmp_dir("audit-2k-fail");
    let table = cps4(&good);
    let params = NetworkParams {
        newest_checkpoint_height: 4,
        tip_window: 0,
        ..MAINNET
    };
    let hook = Arc::new(RecordingHook::default());
    let policy = PowPolicy::new(
        PolicyEngine::new(false),
        AuditPool::with_threads(pool_size(2), Arc::new(ForkFailHasher { fail: fail_bytes }))
            .expect("audit pool builds"),
        hook.clone(),
    )
    .unwrap();
    // The head peer 10.1 serves the cold-start base and the single
    // 2,000-header batch (fastest first, P4-G-F3) — the bad peer serves its
    // coherent fork.
    let fetcher = StubFetcher::new(good.clone(), Poison::default()).serving("10.1.0.1:10226", fork);
    let mut store = Store::open_cold(&dir, 4).unwrap();
    let mut driver = SyncDriver::with_fetcher(params, policy, fetcher, good[0].hash())
        .with_drain_floor(std::time::Duration::from_secs(5));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let report = rt
        .block_on(driver.run(
            &mut store,
            &endpoints_of(&PEERS_AUDIT),
            &tips2k(),
            &RunRequest {
                cps_override: Some(&table),
                mode: SyncMode::Base(4),
                resume_from: None,
                deadline: None,
            },
        ))
        .expect("the run completes (not synced)");

    assert!(
        !report.decision.synced,
        "the pass ends not-synced so the next pass refetches"
    );
    assert_eq!(report.progress.phase, SyncPhase::AuditDrain);

    // The summary reports the single failure out of the full 2,000.
    assert_eq!(report.audit.queued, TIP2K - 4);
    assert_eq!(report.audit.failed, 1, "the fork header failed");
    assert_eq!(report.audit.passed, TIP2K - 5);
    assert_eq!(report.audit.unfinished, 0);
    assert_eq!(
        *hook.bans.lock().unwrap(),
        vec![("10.1.0.1:10226".to_string(), 1000)],
        "the policy banned the serving peer for the failed height"
    );

    // The store was rolled back below the failed height: reopened, the bad
    // height is unreadable and the prefix is intact.
    let mut store = reopened(&dir);
    assert_eq!(
        store.dat.tip_height(),
        Some(999),
        "tip sits just below the failed height"
    );
    assert!(
        store.read_header(1000).is_none(),
        "the bad height is not readable"
    );
    assert_eq!(
        store.read_header(999).unwrap().hash(),
        good[999].hash(),
        "prefix intact"
    );
}

/// P4-G-F2: the drain no longer waits — a slow auditor (5 ms/hash: ~5 s
/// for the 2,000-header Audit class) keeps hashing **after** the run
/// returns: `synced` is the tip window's verdict, the mark sits below the
/// lowest unfinished audit, and the run takes seconds instead of the old
/// drain's `max(30 s, queued × 50 ms)` floor (100 s here).
#[test]
fn slow_audits_do_not_block_synced() {
    /// Instant-passing hash with a fixed per-hash sleep (the slow auditor).
    struct SlowAuditor {
        delay: std::time::Duration,
    }

    impl PowHasher for SlowAuditor {
        fn pow_hash(&self, _header: &[u8; 80]) -> [u8; 32] {
            std::thread::sleep(self.delay);
            [0u8; 32]
        }
    }

    let good = build_chain_pow(TIP2K);
    let dir = tmp_dir("audit-slow");
    let table = cps4(&good);
    let params = NetworkParams {
        newest_checkpoint_height: 4,
        tip_window: 0,
        ..MAINNET
    };
    let hook = Arc::new(RecordingHook::default());
    let policy = PowPolicy::new(
        PolicyEngine::new(false),
        AuditPool::with_threads(
            pool_size(2),
            Arc::new(SlowAuditor {
                delay: std::time::Duration::from_millis(5),
            }),
        )
        .expect("audit pool builds"),
        hook.clone(),
    )
    .unwrap();
    let fetcher = StubFetcher::new(good.clone(), Poison::default());
    let mut store = Store::open_cold(&dir, 4).unwrap();
    // Production shape: no drain floor — the run must not wait on the
    // background audits.
    let mut driver = SyncDriver::with_fetcher(params, policy, fetcher, good[0].hash());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let t0 = std::time::Instant::now();
    let report = rt
        .block_on(driver.run(
            &mut store,
            &endpoints_of(&PEERS_AUDIT),
            &tips2k(),
            &RunRequest {
                cps_override: Some(&table),
                mode: SyncMode::Base(4),
                resume_from: None,
                deadline: None,
            },
        ))
        .expect("the full batch must sync");
    let elapsed = t0.elapsed();

    assert!(
        report.decision.synced,
        "synced waits for the tip window only, not the audit"
    );
    assert_eq!(report.decision.consensus, Some(TIP2K));
    assert_eq!(
        report.audit.queued,
        TIP2K - 4,
        "every batch header queued for the background audit"
    );
    assert!(
        report.audit.unfinished > 0,
        "the slow auditor is still hashing after the run returned ({} passed)",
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
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "the run must not wait on the background audits (took {elapsed:?}; \
         the old drain waited up to 100 s here)"
    );
    // Every header landed; only the audit mark lags them.
    assert_eq!(reopened(&dir).dat.tip_height(), Some(TIP2K));
}

// --------------------------------------------------------------------------
// P4-G-F3: batches from fast peers; the audit waits for the tip window
// --------------------------------------------------------------------------

/// A fetcher wrapper whose first batch attempt at `slow` takes longer than
/// the driver's 5 s batch timeout (P4-G-F3 decision 1): the driver
/// re-requests the batch from the next peer and the slow one moves to the
/// back for the rest of the run. The cold-start base header is not slowed
/// (the test is about header *batches*).
#[derive(Clone)]
struct SlowFirstFetcher {
    inner: StubFetcher,
    /// The endpoint string that gets the slow first attempt.
    slow: String,
    /// The slow-attempt delay (must exceed the driver's 5 s cap).
    delay: std::time::Duration,
    /// Whether the slow attempt was already consumed.
    slow_done: Arc<AtomicBool>,
    /// `(who, start)` per batch attempt the driver started — including a
    /// timed-out attempt (the stub's call log records only calls that ran
    /// to completion; a timed-out future is dropped mid-sleep).
    attempts: Arc<Mutex<Vec<(String, u64)>>>,
}

impl SegmentFetcher for SlowFirstFetcher {
    fn fetch_headers<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        locator: BlockHash,
        start_height: u64,
        max: usize,
        stop: BlockHash,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<BlockHeader>, SyncError>> + Send + 'a>>
    where
        Self: 'a,
    {
        let who = format!("{}:{}", endpoint.host, endpoint.port);
        let inner_fut = self
            .inner
            .fetch_headers(endpoint, locator, start_height, max, stop);
        let slow = self.slow == who && !self.slow_done.swap(true, Ordering::Relaxed);
        let attempts = Arc::clone(&self.attempts);
        let delay = self.delay;
        Box::pin(async move {
            attempts.lock().unwrap().push((who.clone(), start_height));
            if slow {
                tokio::time::sleep(delay).await;
            }
            inner_fut.await
        })
    }

    fn fetch_block_header<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        hash: BlockHash,
    ) -> Pin<Box<dyn Future<Output = Result<BlockHeader, SyncError>> + Send + 'a>>
    where
        Self: 'a,
    {
        self.inner.fetch_block_header(endpoint, hash)
    }
}

/// P4-G-F3 decision 1: with one slow peer (its batch exceeds the 5 s cap),
/// the batch is re-requested from the next peer and the slow one moves to
/// the back — the run still completes, no ban fires (bans are unchanged),
/// and only the first batch pays the timeout.
#[test]
fn a_batch_that_times_out_moves_to_the_next_peer() {
    let chain = build_chain(TIP);
    let table = cps(&chain);
    let dir = tmp_dir("slow-peer");
    let mut store = Store::open_cold(&dir, 4).unwrap();
    let policy = PowPolicy::new(
        PolicyEngine::new(false),
        AuditPool::with_threads(pool_size(2), Arc::new(ZeroHasher)).expect("audit pool builds"),
        Arc::new(NoopHook),
    )
    .unwrap();
    let fetcher = SlowFirstFetcher {
        inner: StubFetcher::new(chain, Poison::default()),
        slow: "10.1.0.1:10226".to_string(),
        delay: std::time::Duration::from_millis(5_200),
        slow_done: Arc::new(AtomicBool::new(false)),
        attempts: Arc::new(Mutex::new(Vec::new())),
    };
    let mut driver =
        SyncDriver::with_fetcher(MAINNET, policy, fetcher.clone(), build_chain(0)[0].hash());
    let t0 = Instant::now();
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
        .expect("sync run completes");
    let elapsed = t0.elapsed();

    assert!(
        report.decision.synced,
        "the run completes despite the slow peer"
    );
    assert!(
        report.bans.entries().is_empty(),
        "a timeout is not a ban (bans unchanged)"
    );

    // The first segment (start 5) was attempted on 10.1 (the head peer,
    // lane 0) and its attempt timed out (5.2 s > the 5 s cap); another
    // peer served the segment. The second segment (start 9) went to its
    // own lane (10.2) in parallel — P6-F014a: the lanes race, so the
    // log is judged order-insensitively (the multiset is pinned, not
    // the order).
    let attempts = fetcher.attempts.lock().unwrap().clone();
    assert_eq!(
        attempts.len(),
        3,
        "exactly three batch attempts (no refetch loop): {attempts:?}"
    );
    assert!(
        attempts
            .iter()
            .any(|(w, s)| w == "10.1.0.1:10226" && *s == 5),
        "the head peer was tried first and timed out: {attempts:?}"
    );
    assert!(
        attempts
            .iter()
            .any(|(w, s)| *s == 5 && w != "10.1.0.1:10226"),
        "the timed-out segment was re-requested from another peer: {attempts:?}"
    );
    assert!(
        attempts.iter().any(|(_, s)| *s == 9),
        "the second segment was fetched: {attempts:?}"
    );
    assert!(
        !attempts
            .iter()
            .filter(|(w, _)| w == "10.1.0.1:10226")
            .count()
            > 1,
        "the demoted slow peer is visited at most once: {attempts:?}"
    );
    // The timed-out batch never landed from the slow peer: its only
    // attempt was dropped mid-flight.
    assert!(
        !fetcher
            .inner
            .calls()
            .iter()
            .any(|(who, _, _)| who == "10.1.0.1:10226"),
        "nothing was served by the slow peer: {:?}",
        fetcher.inner.calls()
    );
    assert!(
        elapsed < std::time::Duration::from_secs(12),
        "only the first batch waited on the slow peer (took {elapsed:?})"
    );
}

/// P6-F014a: scripted header peers with a per-fetch delay — N lanes
/// finish in about 1/N of one lane, and the stored bytes are identical
/// to the single-lane run. Four 750-header segments (checkpoints at
/// 754/1504/2254): each segment is one 750-header fetch, so a single
/// peer pays four serial delays while four peers pay them in parallel.
#[test]
fn four_lanes_finish_in_about_quarter_of_one_lane_and_store_identical_bytes() {
    const TIP4: u64 = 3000;
    const DELAY: std::time::Duration = std::time::Duration::from_millis(250);

    let good = build_chain_pow(TIP4);
    let mut entries: Vec<Checkpoint> = [4u64, 754, 1504, 2254]
        .into_iter()
        .map(|h| checkpoint(h, &good[h as usize]))
        .collect();
    entries.extend_from_slice(CORE_CPS);
    entries.sort_by_key(|c| c.height);
    let table = CheckpointTable::load(&entries).expect("checkpoint table loads");

    /// One run against `peers` whose `fetch_headers` calls each sleep
    /// `delay`: returns the end-to-end wall time, the FETCH-phase wall
    /// time (first fetch started → last fetch returned) and the store dir.
    fn timed_run(
        good: &[BlockHeader],
        table: &CheckpointTable,
        tip: u64,
        peers: &[&str],
        delay: std::time::Duration,
    ) -> (std::time::Duration, std::time::Duration, std::path::PathBuf) {
        let dir = tmp_dir("lanes");
        let mut store = Store::open_cold(&dir, 4).unwrap();
        let policy = PowPolicy::new(
            PolicyEngine::new(false),
            AuditPool::with_threads(pool_size(2), Arc::new(ZeroHasher)).expect("audit pool builds"),
            Arc::new(NoopHook),
        )
        .unwrap();
        let fetcher = TimedFetcher {
            inner: StubFetcher::new(good.to_vec(), Poison::default()),
            fetch_started: Arc::new(Mutex::new(Vec::new())),
            fetch_returned: Arc::new(Mutex::new(Vec::new())),
            delay,
        };
        let mut driver = SyncDriver::with_fetcher(MAINNET, policy, fetcher.clone(), good[0].hash());
        let eps: Vec<Endpoint> = peers.iter().map(|p| ep(p)).collect();
        let tips: Vec<PeerTip> = eps
            .iter()
            .map(|e| PeerTip {
                endpoint: e.clone(),
                height: tip,
            })
            .collect();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let t0 = Instant::now();
        let report = rt
            .block_on(driver.run(
                &mut store,
                &eps,
                &tips,
                &RunRequest {
                    cps_override: Some(table),
                    mode: SyncMode::Base(4),
                    resume_from: None,
                    deadline: None,
                },
            ))
            .expect("sync run completes");
        let elapsed = t0.elapsed();
        assert_eq!(
            report.progress.height, tip,
            "the run reaches the fixture tip"
        );
        // Fetch-phase window: all `fetch_headers` calls sit in phase A;
        // the verify cost runs after the last fetch returned (phase B).
        let started = fetcher.fetch_started.lock().unwrap().clone();
        let returned = fetcher.fetch_returned.lock().unwrap().clone();
        assert!(
            !started.is_empty() && !returned.is_empty(),
            "the run fetched batches"
        );
        let t_fetch = *returned.last().unwrap() - *started.first().unwrap();
        (elapsed, t_fetch, dir)
    }

    let single_peers = ["10.1.0.1:10226"];
    let four_peers = [
        "10.1.0.1:10226",
        "10.2.0.1:10226",
        "10.3.0.1:10226",
        "10.4.0.1:10226",
    ];
    let (t_one, tf_one, dir_one) = timed_run(&good, &table, TIP4, &single_peers, DELAY);
    let (t_four, tf_four, dir_four) = timed_run(&good, &table, TIP4, &four_peers, DELAY);

    assert!(
        t_one > 3 * DELAY,
        "the single lane pays all four serial delays ({t_one:?})"
    );
    // P6-F014a-R note 2: both runs pay the same real verify cost V, which
    // sat inside the measured window and ate the margin (ratio 0.445
    // against the 0.5 bound when both GPUs built at once). The
    // parallelism claim is asserted on the FETCH phase only — the
    // scripted link delays — which excludes V entirely.
    assert!(
        tf_one >= 4 * DELAY,
        "the single lane's fetch window pays the four delays serially ({tf_one:?})"
    );
    assert!(
        tf_four < tf_one / 2,
        "four lanes fetch in about a quarter of one lane ({tf_four:?} vs {tf_one:?})"
    );
    assert!(
        tf_four >= DELAY,
        "a lane cannot beat one round trip ({tf_four:?})"
    );
    assert!(
        t_four < t_one,
        "end-to-end, four lanes still finish first ({t_four:?} vs {t_one:?})"
    );
    eprintln!(
        "four_lanes margins: fetch {tf_four:?}/{tf_one:?} = {:.3} (claim ≈ 0.25, \
         bound < 0.5), e2e {t_four:?}/{t_one:?} = {:.3}",
        tf_four.as_secs_f64() / tf_one.as_secs_f64(),
        t_four.as_secs_f64() / t_one.as_secs_f64()
    );

    // The stored bytes are identical: every stored header equals the
    // fixture chain in both runs.
    let mut s_one = reopened(&dir_one);
    let mut s_four = reopened(&dir_four);
    assert_eq!(s_one.dat.tip_height(), Some(TIP4));
    assert_eq!(s_four.dat.tip_height(), Some(TIP4));
    for h in 4..=TIP4 {
        assert_eq!(
            s_one.read_header(h).unwrap().hash(),
            good[h as usize].hash(),
            "single-lane run: height {h}"
        );
        assert_eq!(
            s_four.read_header(h).unwrap().hash(),
            good[h as usize].hash(),
            "four-lane run: height {h}"
        );
    }
}

/// A [`PowHasher`] that records the wall time of its first preimage
/// (P4-G-F3 decision 2: the pool's first hash must come after the run's
/// last fetch — the pool stays idle during the run).
#[derive(Clone, Default)]
struct TimedHasher {
    first: Arc<Mutex<Option<Instant>>>,
}

impl PowHasher for TimedHasher {
    fn pow_hash(&self, _header: &[u8; 80]) -> [u8; 32] {
        self.first.lock().unwrap().get_or_insert(Instant::now());
        [0u8; 32]
    }
}

/// A fetcher wrapper that records when every `fetch_headers` call returns
/// (P4-G-F3: the deferred release must come after the last of these).
#[derive(Clone)]
struct TimedFetcher {
    inner: StubFetcher,
    /// Wall time at which each `fetch_headers` call started.
    fetch_started: Arc<Mutex<Vec<Instant>>>,
    /// Wall time at which each `fetch_headers` call returned.
    fetch_returned: Arc<Mutex<Vec<Instant>>>,
    /// Per-call link delay (keeps the run from degenerating to a
    /// zero-duration download).
    delay: std::time::Duration,
}

impl SegmentFetcher for TimedFetcher {
    fn fetch_headers<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        locator: BlockHash,
        start_height: u64,
        max: usize,
        stop: BlockHash,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<BlockHeader>, SyncError>> + Send + 'a>>
    where
        Self: 'a,
    {
        let inner_fut = self
            .inner
            .fetch_headers(endpoint, locator, start_height, max, stop);
        let started = Arc::clone(&self.fetch_started);
        let times = Arc::clone(&self.fetch_returned);
        let delay = self.delay;
        Box::pin(async move {
            started.lock().unwrap().push(Instant::now());
            if delay > std::time::Duration::ZERO {
                tokio::time::sleep(delay).await;
            }
            let res = inner_fut.await;
            times.lock().unwrap().push(Instant::now());
            res
        })
    }

    fn fetch_block_header<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        hash: BlockHash,
    ) -> Pin<Box<dyn Future<Output = Result<BlockHeader, SyncError>> + Send + 'a>>
    where
        Self: 'a,
    {
        self.inner.fetch_block_header(endpoint, hash)
    }
}

/// P4-G-F3 decision 2: the pool gets no audit item until the tip window
/// has passed its synchronous gate — the pool's first hash comes only
/// after the last fetch returned — and every item is released afterwards
/// (all of it queued, all of it audited).
#[test]
fn the_pool_stays_idle_until_the_download_is_done() {
    let good = build_chain_pow(TIP2K);
    let dir = tmp_dir("audit-deferred");
    let table = cps4(&good);
    let params = NetworkParams {
        newest_checkpoint_height: 4,
        tip_window: 0,
        ..MAINNET
    };
    let hook = Arc::new(RecordingHook::default());
    let hashing = Arc::new(TimedHasher::default());
    let policy = PowPolicy::new(
        PolicyEngine::new(false),
        AuditPool::with_threads(pool_size(2), hashing.clone()).expect("audit pool builds"),
        hook.clone(),
    )
    .unwrap();
    let fetcher = TimedFetcher {
        inner: StubFetcher::new(good.clone(), Poison::default()),
        fetch_started: Arc::new(Mutex::new(Vec::new())),
        fetch_returned: Arc::new(Mutex::new(Vec::new())),
        delay: std::time::Duration::from_millis(30),
    };
    let mut store = Store::open_cold(&dir, 4).unwrap();
    let mut driver = SyncDriver::with_fetcher(params, policy, fetcher.clone(), good[0].hash())
        .with_drain_floor(std::time::Duration::from_secs(5));
    let report = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(driver.run(
            &mut store,
            &endpoints_of(&PEERS_AUDIT),
            &tips2k(),
            &RunRequest {
                cps_override: Some(&table),
                mode: SyncMode::Base(4),
                resume_from: None,
                deadline: None,
            },
        ))
        .expect("the full batch must sync");

    assert!(report.decision.synced, "synced is the tip window's verdict");
    // Every item was released — after the run, not during: the pool's
    // first hash came only after the last fetch returned.
    assert_eq!(
        report.audit.queued,
        TIP2K - 4,
        "every item queued for the background audit"
    );
    assert_eq!(report.audit.passed, TIP2K - 4, "every item audited");
    assert_eq!(report.audit.unfinished, 0);
    let first_hash = match *hashing.first.lock().unwrap() {
        Some(t) => t,
        None => panic!("the pool hashed the released items"),
    };
    let returned = fetcher.fetch_returned.lock().unwrap().clone();
    assert!(!returned.is_empty(), "the run fetched at least one batch");
    let last_fetch = *returned.last().unwrap();
    assert!(
        first_hash >= last_fetch,
        "the pool hashed before the download finished (first hash {:?}, \
         last fetch returned {:?})",
        first_hash,
        last_fetch
    );
    assert!(hook.bans.lock().unwrap().is_empty(), "nothing banned");
}
