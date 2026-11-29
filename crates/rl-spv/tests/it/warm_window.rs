//! Warm-window tests for sync-from-any-checkpoint (P5-FX-016f, PLAN §3.3).
//!
//! A sync anchored at a checkpoint WITHOUT embedded pre-headers (any base
//! except the newest checkpoint and genesis) must fetch its 60-header DGW
//! window BEFORE the first diffbits gate above the base: the window is the
//! `[prev row + 1 .. base)` segment tail (`getheaders`, locator = the
//! previous row's hash, stop = the base row's hash — the §5.4 segment
//! rule), linked exactly into the checkpoint, and seeded so the dat opens
//! 60 records below the base. Without it the first gate fails closed to
//! `powLimit`, which a real-difficulty header never matches (the F2 stall).
//!
//! Synthetic fixture chain (`build_chain_pow`: nBits self-consistent per
//! height via `next_work_required`, so headers above the base carry REAL
//! difficulty — not powLimit). Checkpoints: synthetic rows at `P = 5200`
//! (the row below the base), `A = 6000` (the non-newest base) and
//! `B = 8000` (the extension test's old base), plus the Core rows
//! (`CheckpointTable::load` requires them hash-exact).
#![forbid(unsafe_code)]
// clippy's `allow-unwrap-in-tests` (clippy.toml) only covers code inside #[test]
// fns; this rig's helpers (stub fetcher, fixture builders) live outside them.
// Panicking on a broken fixture is the intended test behaviour, so relax the
// workspace deny for this file only.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rl_p2p::peer::transport::Endpoint;
use rl_primitives::block::{BlockHash, BlockHeader};
use rl_primitives::network::Params;
use rl_spv::live::{extend_headers, fetch_checkpoint_window, header_run_store};
use rl_spv::params::MAINNET;
use rl_spv::pow::pool::{AuditPool, pool_size};
use rl_spv::pow::verify::{PeerBanHook, PolicyEngine, PowHasher, PowPolicy};
use rl_spv::pow::{HeaderMeta, PowParams, next_work_required};
use rl_spv::store::headers_dat;
use rl_spv::store::{Checkpoint, CheckpointTable, MAINNET as CORE_CPS, Store, U256};
use rl_spv::sync::{PeerTip, RunRequest, SegmentFetcher, SyncDriver, SyncError, SyncMode};

/// The non-newest checkpoint the tests sync from (F2's shape: a birthday
/// cover base with no embedded pre-headers).
const A: u64 = 6000;
/// The checkpoint row below `A` (the segment locator start).
const P: u64 = 5200;
/// The extension test's old store base.
const B: u64 = 8000;
/// Fixture chain tip.
const TIP: u64 = 8040;
/// mainnet powLimit compact (`CMainParams::powLimit`).
const POW_LIMIT: u32 = 0x207f_ffff;
/// The DGW window size (mainnet `dgw_blocks_avg`).
const DGW: u64 = PowParams::MAINNET.dgw_blocks_avg;

// ---------------------------------------------------------- fixture chain

/// Fixture chain whose nBits are *correct per height*: for every
/// `h > 4` the bits are what the driver computes for the header at `h` —
/// the difficulty engine over the same prior window the driver builds.
/// With `TIP ≥ 2000` headers above the base carry REAL difficulty (the
/// DGW branch of `next_work_required`), so a window-less gate's
/// fail-closed `powLimit` never matches — the F2 stall shape.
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

/// Synthetic table: rows at P, A and B (fixture chain hashes — synthetic
/// rows may carry any hash, only the Core rows are hash-checked) + the
/// Core rows.
fn cps(chain: &[BlockHeader]) -> CheckpointTable {
    let mut entries = vec![
        checkpoint(P, &chain[P as usize]),
        checkpoint(A, &chain[A as usize]),
        checkpoint(B, &chain[B as usize]),
    ];
    entries.extend_from_slice(CORE_CPS);
    entries.sort_by_key(|c| c.height);
    CheckpointTable::load(&entries).expect("synthetic checkpoint table loads")
}

// ------------------------------------------------------------- stub fetcher

#[derive(Default)]
struct Poison {
    /// While an endpoint stays in this set, corrupt the linkage of the
    /// second header of EVERY batch it serves (zero its `prev_block`) —
    /// sticky, so retrying the same peer serves the broken linkage again.
    bad_link: HashSet<String>,
    /// One-shot: flip the nonce of the last header of the next
    /// segment-completing batch from this endpoint (terminal hash ≠ row).
    bad_end: HashSet<String>,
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
        let who = format!("{}:{}", endpoint.host, endpoint.port);
        let chain = Arc::clone(&self.chain);
        let poison = Arc::clone(&self.poison);
        let calls = Arc::clone(&self.calls);
        Box::pin(async move {
            let last = (start_height + max as u64 - 1).min(chain.len() as u64 - 1);
            let mut out: Vec<BlockHeader> = Vec::new();
            for h in start_height..=last {
                let mut hdr = chain[h as usize];
                {
                    let p = poison.lock().unwrap();
                    if p.bad_link.contains(&who) && h == start_height + 1 {
                        hdr.prev_block = BlockHash::ZERO;
                    }
                }
                out.push(hdr);
            }
            {
                let mut p = poison.lock().unwrap();
                if stop != BlockHash::ZERO
                    && p.bad_end.remove(&who)
                    && let Some(last_hdr) = out.last_mut()
                {
                    last_hdr.nonce += 1;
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
        "rl-spv-warm-window-{}-{}-{tag}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn genesis() -> BlockHash {
    Params::MAINNET.genesis_hash
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

fn policy() -> PowPolicy {
    PowPolicy::new(
        PolicyEngine::new(false),
        AuditPool::with_threads(pool_size(2), Arc::new(ZeroHasher)).expect("audit pool builds"),
        Arc::new(NoopHook),
    )
    .unwrap()
}

fn block_on<F: Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

/// Run the sync driver to completion from `SyncMode::Base(base)` against
/// the stub peers (the driver closes the store; reopen to inspect).
fn run_driver(store: &mut Store, table: &CheckpointTable, fetcher: &StubFetcher, base: u64) {
    let pol = policy();
    let mut driver = SyncDriver::with_fetcher(MAINNET, pol, fetcher.clone(), genesis());
    let report = block_on(driver.run(
        store,
        &endpoints(),
        &tips(),
        &RunRequest {
            cps_override: Some(table),
            mode: SyncMode::Base(base),
            resume_from: None,
            deadline: None,
        },
    ))
    .expect("sync run succeeds");
    assert!(
        report.decision.synced,
        "the run must reach the announced tip (it stalled at the DGW gate)"
    );
}

/// The extension core over `[A..B)` (the live `extend_down` composition:
/// the fetched window's metas ride the gate window, the temp file takes
/// the verified `[A..B)` records).
fn run_extension(
    fetcher: &StubFetcher,
    dir: &std::path::Path,
    rows: &[Checkpoint],
    window: Vec<HeaderMeta>,
    policy: &PowPolicy,
) -> Result<u64, SyncError> {
    let dir = dir.to_path_buf();
    let mut persist = |batch: &[BlockHeader]| -> Result<(), String> {
        headers_dat::append_extension_records(&dir, batch).map_err(|e| e.to_string())
    };
    let mut rewind = |through: u64| -> Result<Vec<BlockHeader>, String> {
        headers_dat::rewind_extension_records(&dir, through - A + 1).map_err(|e| e.to_string())
    };
    block_on(extend_headers(
        fetcher,
        &endpoints(),
        rows,
        A,
        B,
        A,
        window,
        BlockHash::ZERO,
        B,
        &MAINNET,
        policy,
        genesis(),
        deadline(),
        &NoopHook,
        &mut persist,
        &mut rewind,
    ))
}

/// The pass's anchor for a cover run: the lowest checkpoint at or above
/// the store's base (the `pass_driver` cover rule).
fn anchor_above(rows: &[Checkpoint], store_base: u64) -> u64 {
    rows.iter()
        .filter(|c| c.height >= store_base)
        .map(|c| c.height)
        .min()
        .expect("a checkpoint anchors the store")
}

/// Like [`run_driver`] but with an explicit resume height and the report
/// handed back (the caller asserts the verdict).
fn driver_run(
    store: &mut Store,
    table: &CheckpointTable,
    fetcher: &StubFetcher,
    anchor: u64,
    resume: Option<u64>,
) -> rl_spv::sync::SyncReport {
    let pol = policy();
    let mut driver = SyncDriver::with_fetcher(MAINNET, pol, fetcher.clone(), genesis());
    block_on(driver.run(
        store,
        &endpoints(),
        &tips(),
        &RunRequest {
            cps_override: Some(table),
            mode: SyncMode::Base(anchor),
            resume_from: resume,
            deadline: None,
        },
    ))
    .expect("the sync run completes (a store the run cannot fill ends in an error)")
}

// ------------------------------------------------------------------- tests

/// Card test 1: a cold store at a non-newest checkpoint with real
/// difficulty above the base — the window is fetched (segment rule:
/// starts after the previous row), the header at `A+1` passes the DGW
/// gate, and the sync goes on to the tip.
#[test]
fn cold_store_at_nonnewest_checkpoint_syncs_past_dgw_gate() {
    let chain = build_chain_pow(TIP);
    let table = cps(&chain);
    let rows = table.as_slice().to_vec();
    let dir = tmp_dir("cold");
    let mut store = Store::open_cold(&dir, A - DGW).unwrap();
    let fetcher = StubFetcher::new(chain.clone(), Poison::default());

    let window = block_on(fetch_checkpoint_window(
        &fetcher,
        &endpoints(),
        &rows,
        A,
        genesis(),
        deadline(),
    ))
    .expect("the window fetch succeeds from clean peers");
    assert_eq!(window.len(), DGW as usize);
    assert_eq!(
        window.first().unwrap().hash(),
        chain[(A - DGW) as usize].hash()
    );
    assert_eq!(
        window.last().unwrap().hash(),
        chain[(A - 1) as usize].hash()
    );
    // The §5.4 segment rule: the first batch starts right after the
    // previous checkpoint row.
    assert_eq!(fetcher.calls().first().unwrap().1, P + 1);

    // The F2 shape, pinned directly: an incomplete window fails closed to
    // the powLimit target (round-tripped through the difficulty engine's
    // canonical compact — not the raw params literal), while the honest
    // header at A+1 has REAL difficulty — without the warm window the
    // first gate can never pass.
    let metas: Vec<HeaderMeta> = chain
        .iter()
        .enumerate()
        .map(|(i, h)| HeaderMeta {
            height: i as u64,
            time: h.time,
            bits: h.bits,
        })
        .collect();
    let fail_closed = next_work_required(
        &metas[((A - 1) as usize)..((A + 1) as usize)],
        &PowParams::MAINNET,
    )
    .0;
    let real_bits = chain[(A + 1) as usize].bits;
    assert_ne!(
        fail_closed, real_bits,
        "the F2 stall shape: the fail-closed gate ({fail_closed}) must never match the honest header's real difficulty ({real_bits})"
    );
    // With the full window the gate's expectation matches the chain.
    let with_window = next_work_required(
        &metas[((A - DGW) as usize)..((A + 1) as usize)],
        &PowParams::MAINNET,
    )
    .0;
    assert_eq!(with_window, real_bits);

    // Seed the window into the dat (the fresh-store layout: 60 records
    // below the base), then cold-start the driver at the base.
    for (i, hdr) in window.iter().enumerate() {
        let h = store.append(hdr).unwrap();
        assert_eq!(h, A - DGW + i as u64, "record {i} at its window height");
    }
    store.close().unwrap();
    let mut store = Store::open(&dir).unwrap();
    run_driver(&mut store, &table, &fetcher, A);

    let mut st = Store::open(&dir).expect("store reopens");
    assert_eq!(st.dat.base_height(), A - DGW);
    assert_eq!(st.dat.len(), TIP - (A - DGW) + 1);
    // The window→base seam links (record A-1 → record A).
    assert_eq!(
        st.read_header(A - 1).unwrap().hash(),
        chain[(A - 1) as usize].hash()
    );
    assert_eq!(
        st.read_header(A).unwrap().prev_block,
        chain[(A - 1) as usize].hash()
    );
}

/// Card test 2: a window that does not link into the checkpoint is
/// rejected and the store stays untouched. Two shapes: a broken linkage
/// mid-segment and a segment that does not end at the row's hash.
#[test]
fn window_that_does_not_link_is_rejected() {
    let chain = build_chain_pow(TIP);
    let table = cps(&chain);
    let rows = table.as_slice().to_vec();
    let dir = tmp_dir("reject");
    let store = Store::open_cold(&dir, A - DGW).unwrap();
    let who = "10.1.0.1:10226";
    let peers = vec![ep(who)];

    // (a) Broken linkage mid-segment (single peer: no rotation escape;
    // the stall cap turns it into a typed error).
    let fetcher = StubFetcher::new(
        chain.clone(),
        Poison {
            bad_link: HashSet::from([who.to_string()]),
            ..Default::default()
        },
    );
    match block_on(fetch_checkpoint_window(
        &fetcher,
        &peers,
        &rows,
        A,
        genesis(),
        deadline(),
    )) {
        Err(SyncError::Linkage { height, .. }) => {
            assert_eq!(height, P + 2, "the second header of the first batch")
        }
        other => panic!("expected a Linkage rejection, got {other:?}"),
    }
    // (b) Segment ends at the wrong hash (trusted row commits to the
    // window — a mismatched tail is a SegmentMismatch, not a shorter window).
    let fetcher = StubFetcher::new(
        chain.clone(),
        Poison {
            bad_end: HashSet::from([who.to_string()]),
            ..Default::default()
        },
    );
    match block_on(fetch_checkpoint_window(
        &fetcher,
        &peers,
        &rows,
        A,
        genesis(),
        deadline(),
    )) {
        Err(SyncError::SegmentMismatch { expected, actual }) => {
            let row_hash = rows.iter().find(|c| c.height == A).unwrap().hash;
            assert_eq!(expected, format!("{row_hash}"));
            assert!(!actual.is_empty(), "the served (corrupt) terminal hash");
        }
        other => panic!("expected a SegmentMismatch rejection, got {other:?}"),
    }

    // Nothing was seeded: the dat is still empty at the opened base.
    assert_eq!(store.dat.len(), 0);
    assert_eq!(store.dat.base_height(), A - DGW);
}

/// Card test 3: a crash partway through seeding the window — the persisted
/// records are a valid prefix of the window, and the next pass resumes by
/// appending the rest (idempotent, like the newest checkpoint's top-up).
#[test]
fn crash_mid_window_resumes() {
    let chain = build_chain_pow(TIP);
    let table = cps(&chain);
    let rows = table.as_slice().to_vec();
    let dir = tmp_dir("resume");
    let mut store = Store::open_cold(&dir, A - DGW).unwrap();
    let fetcher = StubFetcher::new(chain.clone(), Poison::default());
    let window = block_on(fetch_checkpoint_window(
        &fetcher,
        &endpoints(),
        &rows,
        A,
        genesis(),
        deadline(),
    ))
    .expect("the window fetch succeeds");

    // Seed 30 of the 60, then "crash" (close persists exactly those 30).
    for hdr in &window[..30] {
        store.append(hdr).unwrap();
    }
    store.close().unwrap();

    // Reopen: the meta names the lower base; the 30 records sit at the
    // window's heights (the seed's `window_prefix` check).
    let mut st2 = Store::open(&dir).expect("store reopens after the crash");
    assert_eq!(st2.dat.base_height(), A - DGW);
    assert_eq!(st2.dat.len(), 30);
    for i in 0..30u64 {
        let h = st2
            .read_header(A - DGW + i)
            .expect("persisted record present");
        assert_eq!(h.hash(), window[i as usize].hash());
    }
    // The next pass resumes: append the remainder at the right heights.
    for (i, hdr) in window.iter().enumerate().skip(30) {
        let h = st2.append(hdr).unwrap();
        assert_eq!(h, A - DGW + i as u64);
    }
    st2.close().unwrap();

    // The resumed window works end to end: the driver syncs past the gate.
    let mut st3 = Store::open(&dir).unwrap();
    run_driver(&mut st3, &table, &fetcher, A);
    let st = Store::open(&dir).unwrap();
    assert_eq!(st.dat.len(), TIP - (A - DGW) + 1);
}

/// Card test 4: an extension down to an older checkpoint seeds that
/// checkpoint's window — the finalized dat is
/// `window ++ [A..B) ++ [B..TIP]`, based at `A − 60`, linking through B.
#[test]
fn extension_down_seeds_older_checkpoint_window() {
    let chain = build_chain_pow(TIP);
    let table = cps(&chain);
    let rows = table.as_slice().to_vec();
    let dir = tmp_dir("extend");

    // The "existing store": based at B with records [B..TIP].
    let mut store = Store::open_cold(&dir, B).unwrap();
    for hdr in &chain[B as usize..=TIP as usize] {
        store.append(hdr).unwrap();
    }
    store.close().unwrap();
    let mut store = Store::open(&dir).unwrap();

    // Fetch A's window (the §5.4 segment rule).
    let fetcher = StubFetcher::new(chain.clone(), Poison::default());
    let window = block_on(fetch_checkpoint_window(
        &fetcher,
        &endpoints(),
        &rows,
        A,
        genesis(),
        deadline(),
    ))
    .expect("the window fetch succeeds");
    assert_eq!(window.len(), DGW as usize);
    let metas: Vec<HeaderMeta> = window
        .iter()
        .enumerate()
        .map(|(i, h)| HeaderMeta {
            height: A - DGW + i as u64,
            time: h.time,
            bits: h.bits,
        })
        .collect();

    // Run the extension core over [A..B) with the window riding the gate.
    let pol = policy();
    let local = run_extension(&fetcher, &dir, &rows, metas, &pol)
        .expect("the extension verifies to the record before the base");
    assert_eq!(local, B - 1);

    // Finalize with the window: the dat opens 60 records below A.
    let current = store.dat.raw_records().to_vec();
    headers_dat::finish_extension(&dir, store.db(), &current, B - A, A - DGW, &window)
        .expect("finalize swaps in window ++ prefix ++ current");
    store.close().unwrap();

    let mut st = Store::open(&dir).expect("store reopens at the lower base");
    assert_eq!(st.dat.base_height(), A - DGW);
    assert_eq!(st.dat.len(), DGW + (B - A) + (TIP - B + 1));
    // Seam checks: window tail → anchor, prefix tail → old base, tail.
    assert_eq!(
        st.read_header(A - 1).unwrap().hash(),
        window[(DGW - 1) as usize].hash()
    );
    assert_eq!(
        st.read_header(A).unwrap().prev_block,
        chain[(A - 1) as usize].hash()
    );
    assert_eq!(
        st.read_header(B - 1).unwrap().prev_block,
        chain[(B - 2) as usize].hash()
    );
    assert_eq!(st.read_header(B).unwrap().hash(), chain[B as usize].hash());
    assert_eq!(
        st.read_header(TIP).unwrap().hash(),
        chain[TIP as usize].hash()
    );
}

/// P6-X100 (G1, X82b review item 1): a pending base marker with a
/// missing or empty `headers.dat` keeps the OLD base on open — the dat
/// opens empty at that base, and without the header-run reseed the run
/// appends the cover checkpoint as record 0 (the warm-window depth too
/// low), dies in the window walk, and every later run fails its
/// prev-link check. A full header run against the mock peer: the
/// pre-crash store had been extended down to `P` (base `P - DGW`, records
/// to the tip) when the data loss took its headers file; the next run
/// targets `A`, so its base (`A - DGW`) is not the store's — run 1 must
/// end with headers at the right heights (record 0 sits DGW below the
/// cover checkpoint `A`, its hash the chain's at that height; the
/// record at `A` matches the row), and run 2 goes on.
#[test]
fn a_pending_marker_with_a_lost_dat_reseeds_at_the_run_base() {
    let chain = build_chain_pow(TIP);
    let table = cps(&chain);
    let rows = table.as_slice().to_vec();
    let dir = tmp_dir("x100-g1");

    // The pre-crash store: a completed run in the warm-window layout,
    // extended down to `P` (the dat is based 60 below `P`, records to
    // the tip) — then a prune was armed, and the data loss took the
    // headers file with it.
    {
        let mut s = Store::open_cold(&dir, P - DGW).unwrap();
        let records_old = TIP - (P - DGW) + 1;
        for h in &chain[(P - DGW) as usize..=TIP as usize] {
            s.append(h).unwrap();
        }
        s.close().unwrap();
        std::fs::write(
            dir.join(rl_spv::store::prune::PRUNE_PENDING_FILE),
            format!("{}\n{}\n{}\n", P - DGW, P - DGW + 160, records_old),
        )
        .unwrap();
    }
    std::fs::remove_file(dir.join("headers.dat")).unwrap();

    let fetcher = StubFetcher::new(chain.clone(), Poison::default());

    // Run 1 — the run's steps over the store it opens: the warm-window
    // seed (this base has no embedded pre-headers), the driver from the
    // pass's anchor (`A`, whose row is the highest below the tip).
    let mut store = header_run_store(&dir, A - DGW).expect("run 1 opens the store");
    let dbase = store.dat.base_height();
    if dbase == A - DGW {
        let window = block_on(fetch_checkpoint_window(
            &fetcher,
            &endpoints(),
            &rows,
            A,
            genesis(),
            deadline(),
        ))
        .expect("the window fetch succeeds from clean peers");
        assert_eq!(window.len(), DGW as usize);
        for h in &window {
            store.append(h).unwrap();
        }
    }
    let anchor = anchor_above(&rows, dbase);
    let resume = store.dat.tip_height().filter(|&t| t >= anchor);
    let report = driver_run(&mut store, &table, &fetcher, anchor, resume);
    assert!(
        report.decision.synced,
        "run 1 must reach the announced tip (the unreseeded shape appends the cover checkpoint 60 too low and dies in the window walk)"
    );

    // The driver closed the store — reopen and check where the headers
    // landed: record 0 sits DGW below the cover checkpoint, its hash the
    // chain's at that height, the record at the checkpoint the row's.
    let mut st = Store::open(&dir).expect("reopen after run 1");
    assert_eq!(
        st.dat.base_height(),
        A - DGW,
        "record 0 sits DGW below the cover checkpoint — not at the lost old base"
    );
    assert_eq!(
        st.read_header(A - DGW).expect("record 0 decodes").hash(),
        chain[(A - DGW) as usize].hash(),
        "record 0's hash is the chain's at its height"
    );
    assert_eq!(
        st.read_header(A)
            .expect("the checkpoint record decodes")
            .hash(),
        table.get(A).expect("the cover row").hash,
        "the record at the cover checkpoint matches its row"
    );
    assert_eq!(st.dat.tip_height(), Some(TIP));
    drop(st);

    // Run 2 — the next run goes on: the store is NOT reseeded (the dat
    // holds records) and the run resumes at the stored tip.
    let mut store = header_run_store(&dir, A - DGW).expect("run 2 opens the store");
    assert_eq!(
        store.dat.base_height(),
        A - DGW,
        "run 2 is not reseeded — the dat holds records"
    );
    let anchor = anchor_above(&rows, store.dat.base_height());
    let resume = store.dat.tip_height().filter(|&t| t >= anchor);
    let report = driver_run(&mut store, &table, &fetcher, anchor, resume);
    assert!(report.decision.synced, "run 2 goes on");
}
