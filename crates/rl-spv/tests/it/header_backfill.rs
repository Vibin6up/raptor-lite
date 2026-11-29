//! Downward extension of the header store (P5-FX-016a — Fable 016, D3).
//!
//! A restore needs history below the store's base. These tests pin the
//! extension core ([`rl_spv::live::extend_headers`]) and its crash-safe
//! finalizer ([`rl_spv::store::headers_dat::finish_extension`]) against a
//! synthetic fixture chain (the P4F-10 rig): checkpoints A = 4 and B = 8,
//! a store based at B extended DOWN to A gives a store based at A whose
//! headers link through B; a crash between writing and renaming leaves
//! the B store usable; a header that doesn't link fails the extension
//! without touching the store.
#![forbid(unsafe_code)]
// clippy's `allow-unwrap-in-tests` (clippy.toml) only covers code inside #[test]
// fns; this rig's helpers (stub fetcher, fixture builders) live outside them.
// Panicking on a broken fixture is the intended test behaviour, so relax the
// workspace deny for this file only.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rl_p2p::peer::transport::Endpoint;
use rl_primitives::block::{BlockHash, BlockHeader};
use rl_primitives::encoding::Encodable;
use rl_primitives::network::{Chain, Params};
use rl_spv::live::{LiveNet, extend_headers, header_run_store};
use rl_spv::params::MAINNET;
use rl_spv::pow::pool::{AuditPool, pool_size};
use rl_spv::pow::verify::{PeerBanHook, PolicyEngine, PowHasher, PowPolicy};
use rl_spv::pow::{HeaderMeta, PowParams, next_work_required};
use rl_spv::store::headers_dat;
use rl_spv::store::{Checkpoint, CheckpointTable, MAINNET as CORE_CPS, Store, U256};
use rl_spv::sync::{SegmentFetcher, SyncError};

/// Fixture chain tip.
const TIP: u64 = 12;
/// Checkpoint A (the extension target — the older checkpoint).
const A: u64 = 4;
/// Checkpoint B (the store's base — the newer checkpoint).
const B: u64 = 8;
/// mainnet powLimit compact (the fixture runs entirely in the
/// min-difficulty era: the extension window never reaches 61 records, so
/// `next_work_required` fail-closes to powLimit — every header's bits
/// must be powLimit, exactly as here).
const POW_LIMIT: u32 = 0x207f_ffff;

// ---------------------------------------------------------- fixture chain

/// Deterministic fixture chain: `prev_block` links via the parent's stored
/// (wire) hash as-is, `bits = powLimit`, increasing times.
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

/// Synthetic table: checkpoints at A and B (fixture chain) + the five Core
/// rows (`CheckpointTable::load` requires them hash-exact).
fn cps(chain: &[BlockHeader]) -> CheckpointTable {
    let mut entries = vec![
        checkpoint(A, &chain[A as usize]),
        checkpoint(B, &chain[B as usize]),
    ];
    entries.extend_from_slice(CORE_CPS);
    entries.sort_by_key(|c| c.height);
    CheckpointTable::load(&entries).expect("synthetic checkpoint table loads")
}

// ------------------------------------------------------------- stub fetcher

/// One-shot poison flags, keyed by endpoint string.
#[derive(Default)]
struct Poison {
    /// While an endpoint stays in this set, corrupt the linkage of the
    /// second header of EVERY batch it serves (zero its `prev_block`) —
    /// sticky, so rotating back to it serves the broken linkage again.
    bad_link: std::collections::HashSet<String>,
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
        _stop: BlockHash,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<BlockHeader>, SyncError>> + Send + 'a>>
    where
        Self: 'a,
    {
        let who = format!("{}:{}", endpoint.host, endpoint.port);
        let chain = Arc::clone(&self.chain);
        let poison = Arc::clone(&self.poison);
        let calls = Arc::clone(&self.calls);
        Box::pin(async move {
            // At most `max` headers, first at `start_height` (Core's
            // getheaders semantics: MAX_HEADERS_RESULTS bounds the reply).
            let last = (start_height + max as u64 - 1).min(chain.len() as u64 - 1);
            let mut out: Vec<BlockHeader> = Vec::new();
            for h in start_height..=last {
                let mut hdr = chain[h as usize];
                if poison.lock().unwrap().bad_link.contains(&who) && h == start_height + 1 {
                    hdr.prev_block = BlockHash::ZERO;
                }
                out.push(hdr);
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

/// A [`PeerBanHook`] that records its bans (the test asserts which peer
/// misbehaved — and that the incomplete-window zone bans nobody).
#[derive(Clone)]
struct RecordBans {
    rec: Arc<Mutex<Vec<(String, u64)>>>,
}

impl RecordBans {
    fn new() -> Self {
        Self {
            rec: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn taken(&self) -> Vec<(String, u64)> {
        self.rec.lock().unwrap().drain(..).collect()
    }
}

impl PeerBanHook for RecordBans {
    fn ban(&self, peer: &str, height: u64) {
        self.rec.lock().unwrap().push((peer.to_string(), height));
    }
}

fn ep(host: &str) -> Endpoint {
    Endpoint::parse(host).unwrap()
}

const PEERS: [&str; 3] = ["10.1.0.1:10226", "10.2.0.1:10226", "10.3.0.1:10226"];

fn endpoints() -> Vec<Endpoint> {
    PEERS.iter().map(|p| ep(p)).collect()
}

fn tmp_dir(tag: &str) -> std::path::PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let p = std::env::temp_dir().join(format!(
        "rl-spv-header-backfill-{}-{}-{tag}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn policy(bans: &RecordBans) -> PowPolicy {
    PowPolicy::new(
        PolicyEngine::new(false),
        AuditPool::with_threads(pool_size(2), Arc::new(ZeroHasher)).expect("audit pool builds"),
        Arc::new(bans.clone()),
    )
    .unwrap()
}

/// A store based at B (record 0 = the base header at B) with records
/// `B..=TIP` — the "existing store" a restore extends down from.
fn b_store(dir: &std::path::Path, chain: &[BlockHeader]) -> Store {
    let mut store = Store::open_cold(dir, B).unwrap();
    for hdr in &chain[B as usize..=TIP as usize] {
        let h = store.append(hdr).unwrap();
        assert_eq!(h, hdr.nonce as u64, "append writes the next record");
    }
    // Close flushes the records back: the on-disk file is exactly the
    // record count (headroom beyond the data lives in the buffer only —
    // P6-H1), so a reopen derives the count from the file size.
    store.close().unwrap();
    store
}

/// Run the extension core over `[A..B)` with a fresh start (fetching the
/// anchor at A) and persist verified batches to the temp file.
#[allow(clippy::too_many_arguments)] // 8 params — the extension core's full context
fn run_extension(
    fetcher: &StubFetcher,
    dir: &std::path::Path,
    rows: &[Checkpoint],
    start: u64,
    window: Vec<HeaderMeta>,
    cursor: BlockHash,
    policy: &PowPolicy,
    bans: &RecordBans,
) -> Result<u64, SyncError> {
    let dir = dir.to_path_buf();
    let mut persist = |batch: &[BlockHeader]| -> Result<(), String> {
        headers_dat::append_extension_records(&dir, batch).map_err(|e| e.to_string())
    };
    let mut rewind = |through: u64| -> Result<Vec<BlockHeader>, String> {
        headers_dat::rewind_extension_records(&dir, through - A + 1).map_err(|e| e.to_string())
    };
    let deadline = Instant::now() + std::time::Duration::from_secs(30);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(extend_headers(
            fetcher,
            &endpoints(),
            rows,
            A,
            B,
            start,
            window,
            cursor,
            TIP,
            &MAINNET,
            policy,
            Params::MAINNET.genesis_hash,
            deadline,
            bans,
            &mut persist,
            &mut rewind,
        ))
}

// ------------------------------------------------------------------- tests

/// Card test 1: a store based at checkpoint B, extended down to the older
/// checkpoint A, gives a store based at A whose headers link through B.
#[test]
fn extend_down_to_older_checkpoint_links_through_the_base() {
    let chain = build_chain(TIP);
    let table = cps(&chain);
    let rows = table.as_slice().to_vec();
    let dir = tmp_dir("extend");
    let bans = RecordBans::new();
    let pol = policy(&bans);
    let fetcher = StubFetcher::new(chain.clone(), Poison::default());

    let store = b_store(&dir, &chain);
    let before = store.dat.raw_records().to_vec();
    let local = run_extension(
        &fetcher,
        &dir,
        &rows,
        A,
        Vec::new(),
        BlockHash::ZERO,
        &pol,
        &bans,
    )
    .unwrap();
    assert_eq!(
        local,
        B - 1,
        "the extension verifies up to the record before the base"
    );
    // Only the anchor fetch + one batch: getheaders never overshoots.
    let calls = fetcher.calls();
    assert_eq!(
        calls.len(),
        1,
        "one getheaders batch (the anchor rides fetch_block)"
    );
    assert_eq!(calls[0].1, A + 1);

    // Finalize: the temp file holds [A..B); append the store's current
    // records (record 0 = the old base B), commit the new base, swap.
    let current = store.dat.raw_records().to_vec();
    headers_dat::finish_extension(&dir, store.db(), &current, B - A, A, &[]).unwrap();
    drop(store);

    let mut store = Store::open(&dir).expect("the swapped store reopens");
    assert_eq!(store.dat.base_height(), A, "the store is now based at A");
    assert_eq!(store.dat.len(), (TIP - A + 1));
    // Every record matches the fixture chain — the prefix A..B fetched,
    // the suffix B..=TIP carried over byte-for-byte.
    for h in A..=TIP {
        let got = store.dat.read_at(h).expect("record present");
        assert_eq!(got, chain[h as usize], "record {h} matches the chain");
    }
    // Headers link THROUGH B: the base record's parent is the last
    // fetched prefix record.
    assert_eq!(
        store.dat.read_at(B).unwrap().prev_block,
        store.dat.read_at(B - 1).unwrap().hash(),
        "the base header links to the fetched prefix"
    );
    assert!(!dir.join(headers_dat::EXTEND_TMP_FILE).exists());
    // Nothing in the incomplete-window zone was banned (A..B is 4
    // headers, far short of the 61-record difficulty window).
    assert!(
        bans.taken().is_empty(),
        "no ban below the window-contract zone"
    );
    // The swap's byte layout: the fetched prefix followed by the store's
    // original records.
    let after = std::fs::read(dir.join("headers.dat")).unwrap();
    assert_eq!(
        after,
        expected_final_bytes(&chain[A as usize..B as usize], &before)
    );
}

/// Card test 2: a crash injected between writing the temp file and
/// renaming it leaves the B store usable, and the next attempt resumes
/// from the temp file's progress instead of re-fetching.
#[test]
fn crash_between_write_and_rename_keeps_the_b_store_usable() {
    let chain = build_chain(TIP);
    let table = cps(&chain);
    let rows = table.as_slice().to_vec();
    let dir = tmp_dir("crash");
    let bans = RecordBans::new();
    let pol = policy(&bans);
    let fetcher = StubFetcher::new(chain.clone(), Poison::default());

    // The B store is open and usable while a crashed attempt's temp file
    // sits in the directory (records [A..A+2) written, then the process
    // died before the rename — nothing else happens in between).
    drop(b_store(&dir, &chain));
    headers_dat::append_extension_records(&dir, &chain[A as usize..(A + 2) as usize]).unwrap();

    let mut store = Store::open(&dir).expect("the B store opens with a stray temp file present");
    assert_eq!(store.dat.base_height(), B, "the base is untouched");
    assert_eq!(store.dat.len(), (TIP - B + 1));
    assert_eq!(
        store.dat.read_at(B).unwrap(),
        chain[B as usize],
        "the base header is intact"
    );
    drop(store);

    // Resume: the reader reports start = A+2 with the persisted window
    // (its direct parent last) as the cursor for the continued fetch.
    let Some((start, window, cursor)) =
        headers_dat::read_extension_progress(&dir, A, chain[A as usize].hash()).unwrap()
    else {
        panic!("the crashed attempt's progress is resumable");
    };
    assert_eq!(start, A + 2);
    assert_eq!(window.len(), 2);
    assert_eq!(
        window[1].hash(),
        cursor,
        "the cursor is the window's last record"
    );

    let metas: Vec<HeaderMeta> = window
        .iter()
        .enumerate()
        .map(|(i, h)| HeaderMeta {
            height: start - window.len() as u64 + i as u64,
            time: h.time,
            bits: h.bits,
        })
        .collect();
    let local = run_extension(&fetcher, &dir, &rows, start, metas, cursor, &pol, &bans).unwrap();
    assert_eq!(local, B - 1);
    let calls = fetcher.calls();
    assert_eq!(calls.len(), 1, "the resume fetches only the missing tail");
    assert_eq!(calls[0].1, start, "…starting past the persisted progress");

    // Completing the resumed attempt converges on the same final store.
    let store = Store::open(&dir).unwrap();
    let current = store.dat.raw_records().to_vec();
    headers_dat::finish_extension(&dir, store.db(), &current, B - A, A, &[]).unwrap();
    drop(store);
    let mut store = Store::open(&dir).unwrap();
    assert_eq!(store.dat.base_height(), A);
    assert_eq!(store.dat.len(), (TIP - A + 1));
    for h in A..=TIP {
        assert_eq!(store.dat.read_at(h).unwrap(), chain[h as usize]);
    }
}

/// Card test 3: a header that doesn't link fails the extension without
/// touching the store (the temp file keeps only the verified anchor; the
/// B store is untouched; the incomplete-window zone bans nobody).
#[test]
fn a_header_that_does_not_link_fails_without_touching_the_store() {
    let chain = build_chain(TIP);
    let table = cps(&chain);
    let rows = table.as_slice().to_vec();
    let dir = tmp_dir("badlink");
    let bans = RecordBans::new();
    let pol = policy(&bans);
    // Every peer serves the broken linkage (the batch's second header's
    // prev_block zeroed) — the stall cap is exhausted, the attempt fails.
    let poison = Poison {
        bad_link: PEERS.iter().map(|p| p.to_string()).collect(),
    };
    let fetcher = StubFetcher::new(chain.clone(), poison);

    let before = {
        let store = b_store(&dir, &chain);
        let snapshot = store.dat.raw_records().to_vec();
        drop(store);
        snapshot
    };

    let err = run_extension(
        &fetcher,
        &dir,
        &rows,
        A,
        Vec::new(),
        BlockHash::ZERO,
        &pol,
        &bans,
    )
    .expect_err("the broken linkage must fail the extension");
    match &err {
        SyncError::Linkage { height, .. } => {
            assert_eq!(*height, A + 2, "the broken header's height");
        }
        other => panic!("expected a linkage error, got {other}"),
    }

    // The store is untouched: it reopens at B with its exact records.
    let store = Store::open(&dir).expect("the B store is untouched");
    assert_eq!(store.dat.base_height(), B);
    assert_eq!(store.dat.len(), (TIP - B + 1));
    assert_eq!(store.dat.raw_records(), &before[..]);
    drop(store);
    // The failed batch never persisted: the temp file holds the anchor
    // only, so the next attempt resumes from A+1.
    let Some((start, window, cursor)) =
        headers_dat::read_extension_progress(&dir, A, chain[A as usize].hash()).unwrap()
    else {
        panic!("the anchor persisted before the batch was validated");
    };
    assert_eq!(start, A + 1);
    assert_eq!(window.len(), 1);
    assert_eq!(cursor, chain[A as usize].hash());
    // Gate failures below A + 61 are the incomplete-window cold-start
    // contract, not bad data: nobody is banned.
    assert!(bans.taken().is_empty());
}

/// A stale foreign temp file (record 0 ≠ the anchor's row hash) must not
/// be resumed: it is deleted and the fresh start proceeds. (P6-X45c fix
/// round, X45c review C9: before, the reader returned a typed error on
/// every pass and left the file, so an extension whose cover had moved
/// to another row was stuck until the file was removed by hand.)
#[test]
fn a_foreign_temp_file_is_not_resumed() {
    let chain = build_chain(TIP);
    let dir = tmp_dir("foreign");
    drop(b_store(&dir, &chain));
    // A temp file whose record 0 is NOT the anchor (another extension's
    // leftover, e.g. from a store with a different base).
    headers_dat::append_extension_records(&dir, &chain[(A + 1) as usize..(A + 3) as usize])
        .unwrap();
    let tmp = dir.join(headers_dat::EXTEND_TMP_FILE);
    assert!(tmp.exists());
    let progress = headers_dat::read_extension_progress(&dir, A, chain[A as usize].hash())
        .expect("a foreign temp file is no error");
    assert!(progress.is_none(), "nothing to resume: a fresh start");
    assert!(!tmp.exists(), "the foreign temp file is deleted");
    // The fresh start proceeds: the extension runs from the anchor and
    // the temp file holds exactly its own records.
    let bans = RecordBans::new();
    let pol = policy(&bans);
    let fetcher = StubFetcher::new(chain.clone(), Poison::default());
    let table = cps(&chain);
    let local = run_extension(
        &fetcher,
        &dir,
        table.as_slice(),
        A,
        Vec::new(),
        BlockHash::ZERO,
        &pol,
        &bans,
    )
    .unwrap();
    assert_eq!(local, B - 1);
    assert_eq!(x45b_temp(&dir), x45b_bytes(&chain[A as usize..B as usize]));
}

/// Card item 1: a cold store starts at the newest checkpoint at or below
/// the cover-from height (`Some(0)` = genesis, full history); without a
/// cover the legacy birthday rule holds.
#[test]
fn cold_base_resolves_cover_from() {
    let dir = tmp_dir("coldbase");
    let net = LiveNet::new(Chain::Mainnet, &dir, vec![], None).unwrap();
    assert_eq!(net.cold_base_for(Some(0)), Some(0), "full history: genesis");
    let newest = net
        .cold_base_for(Some(u64::MAX))
        .expect("the embedded table loads");
    assert!(newest > 0);
    assert_eq!(net.cold_base_for(Some(u64::MAX)), Some(newest));
    let half = net.cold_base_for(Some(newest / 2)).unwrap_or(0);
    assert!(half <= newest / 2, "never above the cover height");
    // The legacy rule (no cover) never resolves above the newest row.
    assert!(net.cold_base_for(None).unwrap_or(0) <= newest);
}

/// Card item 3: whether the store covers a height — the scan's refusal
/// check (P5-FX-016b): below the base or above the tip it refuses.
#[test]
fn covers_flags_heights_outside_the_store_range() {
    let dir = tmp_dir("covers");
    let chain = build_chain(TIP);
    {
        let mut store = Store::open_cold(&dir, B).unwrap();
        for hdr in &chain[B as usize..=TIP as usize] {
            store.append(hdr).unwrap();
        }
        store.close().unwrap();
    }
    let net = LiveNet::new(Chain::Mainnet, &dir, vec![], None).unwrap();
    assert!(!net.covers(B - 1), "below the base is not covered");
    assert!(net.covers(B), "the base is covered");
    assert!(net.covers(TIP), "the tip is covered");
    assert!(!net.covers(TIP + 1), "above the tip is not covered");
    assert_eq!(net.cover_from(), None, "the default keeps the legacy rule");
    assert_eq!(net.with_cover_from(0).cover_from(), Some(0));
}

// ---------------------------------------------------------------- helpers

/// The bytes a finished extension writes: the fetched prefix followed by
/// the store's original records (assertion helper for the swap layout).
fn expected_final_bytes(prefix: &[BlockHeader], current: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for h in prefix {
        let mut buf = [0u8; 80];
        let mut e = rl_primitives::encoding::Encoder::new();
        h.encode(&mut e).unwrap();
        let v = e.finish();
        assert_eq!(v.len(), 80);
        buf.copy_from_slice(&v);
        out.extend_from_slice(&buf);
    }
    out.extend_from_slice(current);
    out
}

// ---- P6-X45b item 11 (X52b review C3): a poisoned segment is taken back ----

/// The row inside the extended range `[A..X45B_TOP)`: the segment
/// `A+1..=X45B_MID` is held against its hash.
const X45B_MID: u64 = 8;
/// The store's base in these tests (also a row).
const X45B_TOP: u64 = 12;
/// Headers per `getheaders` reply, so a segment takes several batches
/// (mainnet: 2000 per batch, rows 10,000 apart).
const X45B_PER_CALL: usize = 2;

/// A second chain that shares the fixture chain through A and differs
/// above it: well linked, the same bits (it passes the diffbits gate),
/// other hashes.
fn x45b_forged(honest: &[BlockHeader]) -> Vec<BlockHeader> {
    let mut out = honest[..=A as usize].to_vec();
    let mut prev = honest[A as usize].hash();
    for (h, src) in honest.iter().enumerate().skip(A as usize + 1) {
        let hdr = BlockHeader {
            prev_block: prev,
            nonce: 1_000 + h as u32,
            ..*src
        };
        prev = hdr.hash();
        out.push(hdr);
    }
    out
}

fn x45b_rows(chain: &[BlockHeader]) -> CheckpointTable {
    let mut entries = vec![
        checkpoint(A, &chain[A as usize]),
        checkpoint(X45B_MID, &chain[X45B_MID as usize]),
        checkpoint(X45B_TOP, &chain[X45B_TOP as usize]),
    ];
    entries.extend_from_slice(CORE_CPS);
    entries.sort_by_key(|c| c.height);
    CheckpointTable::load(&entries).expect("synthetic checkpoint table loads")
}

/// Peers that answer `getheaders` by its locator, as Core does: the
/// headers after the locator on the peer's own chain, or from height 1
/// when the peer does not know the locator. One peer (`forger`) is on
/// the forged chain.
#[derive(Clone)]
struct X45bFetcher {
    honest: Arc<Vec<BlockHeader>>,
    forged: Arc<Vec<BlockHeader>>,
    forger: String,
    /// `(endpoint, first height served, headers)` per reply.
    calls: Arc<Mutex<Vec<(String, u64, u64)>>>,
}

impl SegmentFetcher for X45bFetcher {
    fn fetch_headers<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        locator: BlockHash,
        _start_height: u64,
        max: usize,
        _stop: BlockHash,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<BlockHeader>, SyncError>> + Send + 'a>>
    where
        Self: 'a,
    {
        let who = format!("{}:{}", endpoint.host, endpoint.port);
        let chain = if who == self.forger {
            Arc::clone(&self.forged)
        } else {
            Arc::clone(&self.honest)
        };
        let calls = Arc::clone(&self.calls);
        Box::pin(async move {
            let first = chain
                .iter()
                .position(|h| h.hash() == locator)
                .map_or(1, |i| i + 1);
            let out: Vec<BlockHeader> = chain
                .iter()
                .skip(first)
                .take(max.min(X45B_PER_CALL))
                .copied()
                .collect();
            calls
                .lock()
                .unwrap()
                .push((who, first as u64, out.len() as u64));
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
        let chain = Arc::clone(&self.honest);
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

/// The extension core over `[A..X45B_TOP)` with the production hooks:
/// verified batches are appended to the temp file, a rewind cuts it.
#[allow(clippy::too_many_arguments)] // the extension core's context
fn x45b_run(
    fetcher: &X45bFetcher,
    peers: &[Endpoint],
    dir: &std::path::Path,
    rows: &[Checkpoint],
    start: u64,
    window: Vec<HeaderMeta>,
    cursor: BlockHash,
    policy: &PowPolicy,
    bans: &RecordBans,
) -> Result<u64, SyncError> {
    let dir = dir.to_path_buf();
    let mut persist = |batch: &[BlockHeader]| -> Result<(), String> {
        headers_dat::append_extension_records(&dir, batch).map_err(|e| e.to_string())
    };
    let mut rewind = |through: u64| -> Result<Vec<BlockHeader>, String> {
        headers_dat::rewind_extension_records(&dir, through - A + 1).map_err(|e| e.to_string())
    };
    let deadline = Instant::now() + std::time::Duration::from_secs(30);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(extend_headers(
            fetcher,
            peers,
            rows,
            A,
            X45B_TOP,
            start,
            window,
            cursor,
            16,
            &MAINNET,
            policy,
            Params::MAINNET.genesis_hash,
            deadline,
            bans,
            &mut persist,
            &mut rewind,
        ))
}

/// The temp file's bytes.
fn x45b_temp(dir: &std::path::Path) -> Vec<u8> {
    std::fs::read(dir.join(headers_dat::EXTEND_TMP_FILE)).unwrap()
}

fn x45b_bytes(headers: &[BlockHeader]) -> Vec<u8> {
    expected_final_bytes(headers, &[])
}

/// P6-X45b item 11 (X52b review C3). The first peer serves a forged,
/// well-linked chain above A. Its first batch (A+1, A+2) passes linkage
/// and the diffbits gate and is persisted; its second reaches the row at
/// `X45B_MID` with another hash. The persisted part of the segment is
/// taken back to A, and the next (honest) peer completes the extension.
/// Before, the forged batch stayed in the temp file, the cursor stayed on
/// the forged chain, every honest peer failed linkage on its first header
/// and the extension could never complete (also not after a restart).
#[test]
fn x45b_a_forged_segment_is_taken_back_and_an_honest_peer_completes() {
    let chain = build_chain(16);
    let forged = x45b_forged(&chain);
    let table = x45b_rows(&chain);
    let dir = tmp_dir("x45b-forged");
    let bans = RecordBans::new();
    let pol = policy(&bans);
    let fetcher = X45bFetcher {
        honest: Arc::new(chain.clone()),
        forged: Arc::new(forged),
        forger: PEERS[0].to_string(),
        calls: Arc::new(Mutex::new(Vec::new())),
    };
    let local = x45b_run(
        &fetcher,
        &endpoints(),
        &dir,
        table.as_slice(),
        A,
        Vec::new(),
        BlockHash::ZERO,
        &pol,
        &bans,
    )
    .expect("the honest peer completes the extension");
    assert_eq!(local, X45B_TOP - 1);
    assert_eq!(
        x45b_temp(&dir),
        x45b_bytes(&chain[A as usize..X45B_TOP as usize]),
        "the temp file holds the honest records A..TOP, each once"
    );
    let calls = fetcher.calls.lock().unwrap().clone();
    assert_eq!(
        calls[..3],
        [
            (PEERS[0].to_string(), A + 1, 2),
            (PEERS[0].to_string(), A + 3, 2),
            (PEERS[1].to_string(), A + 1, 2),
        ],
        "the forger's two batches, then the honest peer is asked from the row at A"
    );
    assert!(
        calls[2..].iter().all(|c| c.0 == PEERS[1]),
        "the honest peer serves the rest: {calls:?}"
    );
}

/// P6-X45b item 11, the restart case. A temp file a previous run left
/// holds the anchor and two forged records (a forging peer that stopped
/// before the row, so nothing was ever held against a hash). The resumed
/// fetch asks an honest peer with the forged cursor; the peer does not
/// know it and answers from its own chain, so its first header does not
/// link. The cursor is the suspect: the temp file is cut back to the row
/// at A, the same peer is asked again (not banned, not rotated away) and
/// the extension completes. Before, every honest peer failed like this
/// on every attempt.
#[test]
fn x45b_a_poisoned_temp_file_is_cut_back_on_resume() {
    let chain = build_chain(16);
    let forged = x45b_forged(&chain);
    let table = x45b_rows(&chain);
    let dir = tmp_dir("x45b-resume");
    let bans = RecordBans::new();
    let pol = policy(&bans);
    headers_dat::append_extension_records(&dir, &forged[A as usize..=(A + 2) as usize]).unwrap();
    let (start, window_hdrs, cursor) =
        headers_dat::read_extension_progress(&dir, A, chain[A as usize].hash())
            .unwrap()
            .expect("the temp file is resumed");
    assert_eq!(start, A + 3);
    assert_eq!(cursor, forged[(A + 2) as usize].hash());
    let window: Vec<HeaderMeta> = window_hdrs
        .iter()
        .enumerate()
        .map(|(i, h)| HeaderMeta {
            height: A + i as u64,
            time: h.time,
            bits: h.bits,
        })
        .collect();
    let fetcher = X45bFetcher {
        honest: Arc::new(chain.clone()),
        forged: Arc::new(forged),
        forger: "none".to_string(),
        calls: Arc::new(Mutex::new(Vec::new())),
    };
    let local = x45b_run(
        &fetcher,
        &endpoints(),
        &dir,
        table.as_slice(),
        start,
        window,
        cursor,
        &pol,
        &bans,
    )
    .expect("the honest peer completes the extension");
    assert_eq!(local, X45B_TOP - 1);
    assert_eq!(
        x45b_temp(&dir),
        x45b_bytes(&chain[A as usize..X45B_TOP as usize]),
        "the forged records are gone; the honest records A..TOP remain"
    );
    let calls = fetcher.calls.lock().unwrap().clone();
    assert_eq!(
        calls[..2],
        [
            (PEERS[0].to_string(), 1, 2),
            (PEERS[0].to_string(), A + 1, 2)
        ],
        "the unknown cursor is answered from height 1; the same peer is then asked from A"
    );
    assert!(calls.iter().all(|c| c.0 == PEERS[0]), "{calls:?}");
    assert!(bans.taken().is_empty(), "nobody is banned for our cursor");
}

// ---- P6-X45c (X45b review C2, C3, C7, C8) ----

/// Like [`x45b_forged`], forking above `fork` instead of above A.
fn x45c_forged_above(honest: &[BlockHeader], fork: u64) -> Vec<BlockHeader> {
    let mut out = honest[..=fork as usize].to_vec();
    let mut prev = honest[fork as usize].hash();
    for (h, src) in honest.iter().enumerate().skip(fork as usize + 1) {
        let hdr = BlockHeader {
            prev_block: prev,
            nonce: 2_000 + h as u32,
            ..*src
        };
        prev = hdr.hash();
        out.push(hdr);
    }
    out
}

/// A store based at `X45B_TOP` holding the records `X45B_TOP..=16`.
fn x45c_top_store(dir: &std::path::Path, chain: &[BlockHeader]) -> Store {
    let mut store = Store::open_cold(dir, X45B_TOP).unwrap();
    for hdr in &chain[X45B_TOP as usize..] {
        store.append(hdr).unwrap();
    }
    store.close().unwrap();
    store
}

/// More replies than any bounded run of these tests needs: the stub
/// panics past it, so a loop that never ends fails the test instead of
/// hanging it.
const X45C_CALL_CAP: usize = 40;

/// Honest peers that answer by locator (as [`X45bFetcher`]), and one
/// hostile peer that alternates: its 1st, 3rd, ... reply is the honest
/// one, its 2nd, 4th, ... starts at height 1, so its first header never
/// links to the cursor.
#[derive(Clone)]
struct X45cAlternator {
    honest: Arc<Vec<BlockHeader>>,
    hostile: String,
    hostile_replies: Arc<AtomicU64>,
    /// Every reply takes this long.
    delay: std::time::Duration,
    /// `(endpoint, first height served, headers)` per reply.
    calls: Arc<Mutex<Vec<(String, u64, u64)>>>,
}

impl SegmentFetcher for X45cAlternator {
    fn fetch_headers<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        locator: BlockHash,
        _start_height: u64,
        max: usize,
        _stop: BlockHash,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<BlockHeader>, SyncError>> + Send + 'a>>
    where
        Self: 'a,
    {
        let who = format!("{}:{}", endpoint.host, endpoint.port);
        let unlinked =
            who == self.hostile && self.hostile_replies.fetch_add(1, Ordering::Relaxed) % 2 == 1;
        let chain = Arc::clone(&self.honest);
        let calls = Arc::clone(&self.calls);
        let delay = self.delay;
        Box::pin(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let first = if unlinked {
                1
            } else {
                chain
                    .iter()
                    .position(|h| h.hash() == locator)
                    .map_or(1, |i| i + 1)
            };
            let out: Vec<BlockHeader> = chain
                .iter()
                .skip(first)
                .take(max.min(X45B_PER_CALL))
                .copied()
                .collect();
            let mut calls = calls.lock().unwrap();
            calls.push((who, first as u64, out.len() as u64));
            assert!(
                calls.len() <= X45C_CALL_CAP,
                "the extension asked {} times: it does not end ({:?} ...)",
                calls.len(),
                &calls[..8]
            );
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
        let chain = Arc::clone(&self.honest);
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

/// P6-X45c item 1 (X45b review C2). The head peer alternates a batch
/// that links and a batch whose first header does not. Before, each
/// unlinked first header above the row was put down to the cursor: the
/// segment was taken back and the SAME peer asked again, without a ban
/// or a rotation, and each good batch reset the stall count. The call
/// never returned (the deadline was only checked between segments).
/// Now the peer is asked again once; its second unlinked first header
/// rotates it away (the segment is taken back again: fix round, X45c
/// review C2), and the next (honest) peer completes the extension in a
/// fixed number of requests.
#[test]
fn x45c_a_peer_that_alternates_good_and_unlinked_batches_is_rotated_away() {
    let chain = build_chain(16);
    let table = x45b_rows(&chain);
    let dir = tmp_dir("x45c-alternate");
    let bans = RecordBans::new();
    let pol = policy(&bans);
    let fetcher = X45cAlternator {
        honest: Arc::new(chain.clone()),
        hostile: PEERS[0].to_string(),
        hostile_replies: Arc::new(AtomicU64::new(0)),
        delay: std::time::Duration::ZERO,
        calls: Arc::new(Mutex::new(Vec::new())),
    };
    let dir2 = dir.clone();
    let mut persist = |batch: &[BlockHeader]| -> Result<(), String> {
        headers_dat::append_extension_records(&dir2, batch).map_err(|e| e.to_string())
    };
    let mut rewind = |through: u64| -> Result<Vec<BlockHeader>, String> {
        headers_dat::rewind_extension_records(&dir2, through - A + 1).map_err(|e| e.to_string())
    };
    let deadline = Instant::now() + std::time::Duration::from_secs(30);
    let local = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(extend_headers(
            &fetcher,
            &endpoints(),
            table.as_slice(),
            A,
            X45B_TOP,
            A,
            Vec::new(),
            BlockHash::ZERO,
            16,
            &MAINNET,
            &pol,
            Params::MAINNET.genesis_hash,
            deadline,
            &bans,
            &mut persist,
            &mut rewind,
        ))
        .expect("the honest peer completes the extension");
    assert_eq!(local, X45B_TOP - 1);
    assert_eq!(
        x45b_temp(&dir),
        x45b_bytes(&chain[A as usize..X45B_TOP as usize]),
        "the temp file holds the honest records A..TOP, each once"
    );
    let calls = fetcher.calls.lock().unwrap().clone();
    let p0 = PEERS[0].to_string();
    let p1 = PEERS[1].to_string();
    assert_eq!(
        calls,
        [
            // A good batch, persisted.
            (p0.clone(), A + 1, 2),
            // Unlinked first header: excused once, the segment is taken
            // back to A and the same peer asked again.
            (p0.clone(), 1, 2),
            (p0.clone(), A + 1, 2),
            // Unlinked again: rotated away, and the segment is taken
            // back to A once more (the cursor stays the suspect).
            (p0, 1, 2),
            // The honest peer starts the segment again and finishes.
            (p1.clone(), A + 1, 2),
            (p1.clone(), A + 3, 2),
            (p1.clone(), X45B_MID + 1, 2),
            (p1, X45B_MID + 3, 1),
        ],
        "eight requests, the hostile peer left behind after its second unlinked batch"
    );
    // Nobody is banned for a first header that does not link above the
    // row (above A + 60 neither: `x45c_an_honest_peer_is_not_banned_...`).
    assert!(bans.taken().is_empty());
}

/// P6-X45c item 1: the deadline also ends the call inside a segment
/// (before, it was only checked between segments). One segment of seven
/// headers, two per reply, every reply 400 ms, a deadline 600 ms after
/// the anchor is in (fix round: the deadline was 60 ms from before the
/// anchor's fsynced write, which a slow disk could use up: zero
/// requests): the call stops with `Deadline` before the segment's
/// fourth request.
#[test]
fn x45c_the_deadline_is_checked_inside_a_segment() {
    let chain = build_chain(16);
    // Rows at A and at the base only: A+1..TOP-1 is one segment.
    let mut entries = vec![
        checkpoint(A, &chain[A as usize]),
        checkpoint(X45B_TOP, &chain[X45B_TOP as usize]),
    ];
    entries.extend_from_slice(CORE_CPS);
    entries.sort_by_key(|c| c.height);
    let table = CheckpointTable::load(&entries).unwrap();
    let dir = tmp_dir("x45c-deadline");
    let bans = RecordBans::new();
    let pol = policy(&bans);
    let fetcher = X45cAlternator {
        honest: Arc::new(chain.clone()),
        hostile: "none".to_string(),
        hostile_replies: Arc::new(AtomicU64::new(0)),
        delay: std::time::Duration::from_millis(400),
        calls: Arc::new(Mutex::new(Vec::new())),
    };
    // The anchor is already in the temp file: no disk write stands
    // between the deadline and the first request.
    headers_dat::append_extension_records(&dir, &chain[A as usize..=A as usize]).unwrap();
    let dir2 = dir.clone();
    let mut persist = |batch: &[BlockHeader]| -> Result<(), String> {
        headers_dat::append_extension_records(&dir2, batch).map_err(|e| e.to_string())
    };
    let mut rewind = |through: u64| -> Result<Vec<BlockHeader>, String> {
        headers_dat::rewind_extension_records(&dir2, through - A + 1).map_err(|e| e.to_string())
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let deadline = Instant::now() + std::time::Duration::from_millis(600);
    let res = rt.block_on(extend_headers(
        &fetcher,
        &endpoints(),
        table.as_slice(),
        A,
        X45B_TOP,
        A + 1,
        vec![HeaderMeta {
            height: A,
            time: chain[A as usize].time,
            bits: chain[A as usize].bits,
        }],
        chain[A as usize].hash(),
        16,
        &MAINNET,
        &pol,
        Params::MAINNET.genesis_hash,
        deadline,
        &bans,
        &mut persist,
        &mut rewind,
    ));
    assert!(matches!(res, Err(SyncError::Deadline)), "{res:?}");
    let calls = fetcher.calls.lock().unwrap().len();
    assert!(
        (1..4).contains(&calls),
        "stopped inside the segment: {calls}"
    );
}

/// P6-X45c item 1: with only the hostile peer to ask, the call ends on
/// the stall count. Headers fetched again after a rewind do not reset
/// it (before, every verified batch did).
#[test]
fn x45c_refetched_headers_do_not_reset_the_stall_count() {
    let chain = build_chain(16);
    let table = x45b_rows(&chain);
    let dir = tmp_dir("x45c-stalls");
    let bans = RecordBans::new();
    let pol = policy(&bans);
    let fetcher = X45cAlternator {
        honest: Arc::new(chain.clone()),
        hostile: PEERS[0].to_string(),
        hostile_replies: Arc::new(AtomicU64::new(0)),
        delay: std::time::Duration::ZERO,
        calls: Arc::new(Mutex::new(Vec::new())),
    };
    let res = {
        let dir2 = dir.clone();
        let mut persist = |batch: &[BlockHeader]| -> Result<(), String> {
            headers_dat::append_extension_records(&dir2, batch).map_err(|e| e.to_string())
        };
        let mut rewind = |through: u64| -> Result<Vec<BlockHeader>, String> {
            headers_dat::rewind_extension_records(&dir2, through - A + 1).map_err(|e| e.to_string())
        };
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(extend_headers(
                &fetcher,
                &endpoints()[..1],
                table.as_slice(),
                A,
                X45B_TOP,
                A,
                Vec::new(),
                BlockHash::ZERO,
                16,
                &MAINNET,
                &pol,
                Params::MAINNET.genesis_hash,
                Instant::now() + std::time::Duration::from_secs(30),
                &bans,
                &mut persist,
                &mut rewind,
            ))
    };
    // One peer: the stall cap is 2. Good (A+1, A+2), unlinked (excused,
    // taken back to A: stall 1), good again (fetched before: no reset),
    // unlinked (stall 2): the call ends.
    assert!(matches!(res, Err(SyncError::Linkage { .. })), "{res:?}");
    assert_eq!(fetcher.calls.lock().unwrap().len(), 4);
}

/// P6-X45c item 2 (X45b review C3). From the last row below the store's
/// base (`X45B_MID`) up to the record before the base, no row commits to
/// the fetched headers. The first peer is honest through the row and
/// serves a forged, well-linked stretch above it. Before, that stretch
/// was persisted and the call returned complete; `finish_extension`
/// then swapped it into `headers.dat`. Now the fetch holds the stretch
/// against the parent hash the store's base record names: the forged
/// stretch is taken back to the row, the peer is rotated away, and the
/// honest peer completes an extension that links through the base.
#[test]
fn x45c_a_forged_last_stretch_is_refused_and_an_honest_peer_completes() {
    let chain = build_chain(16);
    let forged = x45c_forged_above(&chain, X45B_MID);
    let table = x45b_rows(&chain);
    let dir = tmp_dir("x45c-last-stretch");
    let bans = RecordBans::new();
    let pol = policy(&bans);
    let mut store = x45c_top_store(&dir, &chain);
    let base_prev = store.dat.read_at(X45B_TOP).unwrap().prev_block;
    let rows = rl_spv::live::rows_with_base_link(table.as_slice(), A, X45B_TOP, base_prev);
    assert!(
        rows.iter()
            .any(|c| c.height == X45B_TOP - 1 && c.hash == chain[(X45B_TOP - 1) as usize].hash()),
        "the base's parent hash is the end of the last stretch"
    );
    assert_eq!(rows.len(), table.as_slice().len() + 1);
    let fetcher = X45bFetcher {
        honest: Arc::new(chain.clone()),
        forged: Arc::new(forged),
        forger: PEERS[0].to_string(),
        calls: Arc::new(Mutex::new(Vec::new())),
    };
    let local = x45b_run(
        &fetcher,
        &endpoints(),
        &dir,
        &rows,
        A,
        Vec::new(),
        BlockHash::ZERO,
        &pol,
        &bans,
    )
    .expect("the honest peer completes the extension");
    assert_eq!(local, X45B_TOP - 1);
    assert_eq!(
        x45b_temp(&dir),
        x45b_bytes(&chain[A as usize..X45B_TOP as usize]),
        "the temp file holds the honest records A..TOP, each once"
    );
    let p0 = PEERS[0].to_string();
    let p1 = PEERS[1].to_string();
    assert_eq!(
        fetcher.calls.lock().unwrap().clone(),
        [
            (p0.clone(), A + 1, 2),
            (p0.clone(), A + 3, 2),
            // Forged, well linked: persisted on linkage and the gate.
            (p0.clone(), X45B_MID + 1, 2),
            // The forged header at TOP-1 is not the base's parent.
            (p0, X45B_MID + 3, 1),
            // Taken back to the row at MID; the honest peer serves it.
            (p1.clone(), X45B_MID + 1, 2),
            (p1, X45B_MID + 3, 1),
        ]
    );
    // And the result finalizes into a store that links through the base.
    let current = store.dat.raw_records().to_vec();
    headers_dat::finish_extension(&dir, store.db(), &current, X45B_TOP - A, A, &[]).unwrap();
    drop(store);
    let mut store = Store::open(&dir).expect("the swapped store reopens");
    assert_eq!(store.dat.base_height(), A);
    for h in A..=16 {
        assert_eq!(
            store.dat.read_at(h).unwrap(),
            chain[h as usize],
            "record {h}"
        );
    }
}

/// P6-X45c item 2, the finalizer's own guard. A complete temp file whose
/// last stretch is forged (one a build without the check above
/// finished) is not swapped in: `finish_extension` returns a typed
/// error and writes nothing. Cut back to the last row, an honest peer
/// completes it and the swap goes through.
#[test]
fn x45c_a_complete_temp_file_that_does_not_link_to_the_base_is_not_swapped_in() {
    let chain = build_chain(16);
    let forged = x45c_forged_above(&chain, X45B_MID);
    let table = x45b_rows(&chain);
    let dir = tmp_dir("x45c-finish");
    let bans = RecordBans::new();
    let pol = policy(&bans);
    let store = x45c_top_store(&dir, &chain);
    let current = store.dat.raw_records().to_vec();
    let dat_before = std::fs::read(dir.join("headers.dat")).unwrap();
    headers_dat::append_extension_records(&dir, &forged[A as usize..X45B_TOP as usize]).unwrap();
    let temp_before = x45b_temp(&dir);

    assert!(!headers_dat::extension_prefix_links(&dir, &current, X45B_TOP - A).unwrap());
    let err = headers_dat::finish_extension(&dir, store.db(), &current, X45B_TOP - A, A, &[])
        .expect_err("a prefix that does not link to the base is refused");
    assert!(
        matches!(err, rl_spv::store::StoreError::CorruptRecord { .. }),
        "{err:?}"
    );
    assert_eq!(std::fs::read(dir.join("headers.dat")).unwrap(), dat_before);
    assert_eq!(x45b_temp(&dir), temp_before, "the temp file is untouched");
    assert!(!dir.join(headers_dat::EXTEND_FINAL_FILE).exists());
    assert_eq!(
        Store::open(&dir).unwrap().dat.base_height(),
        X45B_TOP,
        "the base in the meta did not move"
    );
    // The window layout (P5-FX-016f) has the same guard. (The window's
    // content does not matter to it; any 1-record window takes that path.)
    headers_dat::finish_extension(
        &dir,
        store.db(),
        &current,
        X45B_TOP - A,
        A - 1,
        &chain[(A - 1) as usize..A as usize],
    )
    .expect_err("refused in the window layout too");
    assert_eq!(std::fs::read(dir.join("headers.dat")).unwrap(), dat_before);
    assert_eq!(x45b_temp(&dir), temp_before);

    // What `extend_down` does next: back to the last row below the base,
    // then the stretch is fetched again.
    let kept = headers_dat::rewind_extension_to_row(
        &dir,
        X45B_MID - A + 1,
        chain[X45B_MID as usize].hash(),
    )
    .unwrap();
    assert_eq!(kept.last().unwrap(), &chain[X45B_MID as usize]);
    let (start, window_hdrs, cursor) =
        headers_dat::read_extension_progress(&dir, A, chain[A as usize].hash())
            .unwrap()
            .unwrap();
    assert_eq!(start, X45B_MID + 1);
    let window: Vec<HeaderMeta> = window_hdrs
        .iter()
        .enumerate()
        .map(|(i, h)| HeaderMeta {
            height: A + i as u64,
            time: h.time,
            bits: h.bits,
        })
        .collect();
    let fetcher = X45bFetcher {
        honest: Arc::new(chain.clone()),
        forged: Arc::new(forged),
        forger: "none".to_string(),
        calls: Arc::new(Mutex::new(Vec::new())),
    };
    let rows = rl_spv::live::rows_with_base_link(
        table.as_slice(),
        A,
        X45B_TOP,
        chain[X45B_TOP as usize].prev_block,
    );
    let local = x45b_run(
        &fetcher,
        &endpoints(),
        &dir,
        &rows,
        start,
        window,
        cursor,
        &pol,
        &bans,
    )
    .unwrap();
    assert_eq!(local, X45B_TOP - 1);
    assert!(headers_dat::extension_prefix_links(&dir, &current, X45B_TOP - A).unwrap());
    headers_dat::finish_extension(&dir, store.db(), &current, X45B_TOP - A, A, &[]).unwrap();
    drop(store);
    let mut store = Store::open(&dir).unwrap();
    assert_eq!(store.dat.base_height(), A);
    for h in A..=16 {
        assert_eq!(
            store.dat.read_at(h).unwrap(),
            chain[h as usize],
            "record {h}"
        );
    }
}

/// P6-X45c item 3 (X45b review C7). A crash in the middle of a batch
/// write leaves a partial record at the end of the temp file. The
/// resume cuts it off and goes on behind the whole records. Before, the
/// file was opened read-only, the cut failed, and every resume returned
/// an I/O error until the file was deleted.
#[test]
fn x45c_a_partial_trailing_record_is_cut_and_the_temp_file_resumes() {
    use std::io::Write as _;
    let chain = build_chain(16);
    let dir = tmp_dir("x45c-partial");
    headers_dat::append_extension_records(&dir, &chain[A as usize..=(A + 2) as usize]).unwrap();
    let path = dir.join(headers_dat::EXTEND_TMP_FILE);
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        f.write_all(&[0xAB; 37]).unwrap();
    }
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 3 * 80 + 37);
    let (start, window, cursor) =
        headers_dat::read_extension_progress(&dir, A, chain[A as usize].hash())
            .expect("a partial record does not fail the resume")
            .expect("the whole records are resumed");
    assert_eq!(start, A + 3);
    assert_eq!(window, chain[A as usize..=(A + 2) as usize]);
    assert_eq!(cursor, chain[(A + 2) as usize].hash());
    assert_eq!(
        x45b_temp(&dir),
        x45b_bytes(&chain[A as usize..=(A + 2) as usize]),
        "the partial record is gone from the file"
    );
    // The next batch lands on a record boundary.
    headers_dat::append_extension_records(&dir, &chain[(A + 3) as usize..=(A + 4) as usize])
        .unwrap();
    assert_eq!(
        x45b_temp(&dir),
        x45b_bytes(&chain[A as usize..=(A + 4) as usize])
    );
}

/// P6-X45c item 4 (X45b review C8). A rewind to a row whose record in
/// the temp file is not that row: nothing can be resumed from there.
/// The temp file is deleted (before, it was left cut at the wrong
/// record, and the next attempt resumed with a cursor no honest peer
/// links to). The next pass starts the extension again from the anchor.
#[test]
fn x45c_a_rewind_to_a_record_that_is_not_the_row_deletes_the_temp_file() {
    let chain = build_chain(16);
    let forged = x45b_forged(&chain);
    let dir = tmp_dir("x45c-not-the-row");
    let path = dir.join(headers_dat::EXTEND_TMP_FILE);
    // The record at MID is the forged chain's, with two more above it.
    headers_dat::append_extension_records(&dir, &forged[A as usize..=(X45B_MID + 2) as usize])
        .unwrap();
    let err = headers_dat::rewind_extension_to_row(
        &dir,
        X45B_MID - A + 1,
        chain[X45B_MID as usize].hash(),
    )
    .expect_err("the kept record is not the row");
    assert!(
        matches!(err, rl_spv::store::StoreError::CorruptRecord { .. }),
        "{err:?}"
    );
    assert!(!path.exists(), "the temp file is deleted");
    assert!(
        headers_dat::read_extension_progress(&dir, A, chain[A as usize].hash())
            .unwrap()
            .is_none(),
        "the next pass starts again from the anchor"
    );

    // The row is there: the same call cuts and returns the kept records.
    headers_dat::append_extension_records(&dir, &chain[A as usize..=(X45B_MID + 2) as usize])
        .unwrap();
    let kept = headers_dat::rewind_extension_to_row(
        &dir,
        X45B_MID - A + 1,
        chain[X45B_MID as usize].hash(),
    )
    .unwrap();
    assert_eq!(kept, chain[A as usize..=X45B_MID as usize]);
    assert_eq!(
        x45b_temp(&dir),
        x45b_bytes(&chain[A as usize..=X45B_MID as usize])
    );
    // A rewind point the file does not hold is refused and nothing is
    // deleted.
    assert!(
        headers_dat::rewind_extension_to_row(&dir, 99, chain[X45B_MID as usize].hash()).is_err()
    );
    assert!(path.exists());
}

// ---- P6-X45c fix round (X45c review C2, C7, C8, C9) ----

/// The store's base in the fix-round tests. Bans start at `A + 61`; the
/// range `[A..X45D_TOP)` reaches well above that.
const X45D_TOP: u64 = 200;
/// Headers per reply.
const X45D_PER_CALL: usize = 35;
/// More replies than any bounded run of these tests needs.
const X45D_CALL_CAP: usize = 60;

/// A fixture chain whose bits follow the difficulty rule exactly as the
/// extension from A sees it: the window starts at A (nothing below it
/// is passed in), so it is incomplete, and the bits are powLimit, until
/// 60 records above A; from there the real rule decides.
fn x45d_chain(tip: u64) -> Vec<BlockHeader> {
    let mut headers: Vec<BlockHeader> = Vec::with_capacity(tip as usize + 1);
    let mut prev = BlockHash::ZERO;
    for h in 0..=tip {
        let bits = if h <= A {
            POW_LIMIT
        } else {
            let from = h.saturating_sub(61).max(A);
            let metas: Vec<HeaderMeta> = (from..h)
                .map(|i| HeaderMeta {
                    height: i,
                    time: headers[i as usize].time,
                    bits: headers[i as usize].bits,
                })
                .collect();
            next_work_required(&metas, &PowParams::MAINNET).0
        };
        let hdr = BlockHeader {
            version: 0x04,
            prev_block: prev,
            merkle_root: BlockHash::ZERO,
            time: 1_700_000_000 + h as u32 * 120,
            bits,
            nonce: h as u32,
        };
        prev = hdr.hash();
        headers.push(hdr);
    }
    headers
}

fn x45d_rows(chain: &[BlockHeader]) -> CheckpointTable {
    let mut entries = vec![
        checkpoint(A, &chain[A as usize]),
        checkpoint(X45D_TOP, &chain[X45D_TOP as usize]),
    ];
    entries.extend_from_slice(CORE_CPS);
    entries.sort_by_key(|c| c.height);
    CheckpointTable::load(&entries).expect("synthetic checkpoint table loads")
}

/// One scripted reply to `getheaders`.
#[derive(Clone, Copy)]
enum X45dReply {
    /// The headers after the locator on the honest chain (from height 1
    /// when the peer does not know the locator, as Core answers).
    Honest,
    /// A forged, well-linked batch on top of the locator (same times
    /// and bits as the honest headers, other hashes).
    Forge,
    /// The honest batch with wrong bits in its last header.
    BadBits,
    /// No headers.
    Empty,
    /// The honest batch from height 1 — the peer does not know the
    /// locator (as Core answers for an unknown one): its first header
    /// does not link to it.
    Unlinked,
    /// The request fails.
    Fail,
}

/// Peers that follow a script: each peer's replies in order, then its
/// `then` reply for ever. A peer without a script is honest.
#[derive(Clone)]
struct X45dFetcher {
    honest: Arc<Vec<BlockHeader>>,
    #[allow(clippy::type_complexity)] // a test stub's script table
    script: Arc<Mutex<HashMap<String, (VecDeque<X45dReply>, X45dReply)>>>,
    /// `(endpoint, first height the peer would serve, headers)` per
    /// reply (first height 1: the peer does not know the locator).
    calls: Arc<Mutex<Vec<(String, u64, u64)>>>,
}

impl X45dFetcher {
    fn new(chain: &[BlockHeader], script: &[(&str, &[X45dReply], X45dReply)]) -> Self {
        Self {
            honest: Arc::new(chain.to_vec()),
            script: Arc::new(Mutex::new(
                script
                    .iter()
                    .map(|(who, replies, then)| {
                        (who.to_string(), (replies.iter().copied().collect(), *then))
                    })
                    .collect(),
            )),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl SegmentFetcher for X45dFetcher {
    fn fetch_headers<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        locator: BlockHash,
        _start_height: u64,
        max: usize,
        _stop: BlockHash,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<BlockHeader>, SyncError>> + Send + 'a>>
    where
        Self: 'a,
    {
        let who = format!("{}:{}", endpoint.host, endpoint.port);
        let reply = self
            .script
            .lock()
            .unwrap()
            .get_mut(&who)
            .map_or(X45dReply::Honest, |(q, then)| {
                q.pop_front().unwrap_or(*then)
            });
        let honest = Arc::clone(&self.honest);
        let calls = Arc::clone(&self.calls);
        Box::pin(async move {
            let known = honest.iter().position(|h| h.hash() == locator);
            let first = known.map_or(1, |i| i + 1);
            let n = max.min(X45D_PER_CALL);
            let res = match reply {
                X45dReply::Empty => Ok(Vec::new()),
                X45dReply::Unlinked => Ok(honest.iter().take(n).copied().collect()),
                X45dReply::Fail => Err(SyncError::FetchBlock {
                    hash: format!("{locator}"),
                    reason: "stub: the request failed".to_string(),
                }),
                X45dReply::Honest => Ok(honest.iter().skip(first).take(n).copied().collect()),
                X45dReply::Forge => {
                    let fork = known.expect("the stub forges on top of an honest cursor") as u64;
                    Ok(x45c_forged_above(&honest, fork)
                        .into_iter()
                        .skip(first)
                        .take(n)
                        .collect())
                }
                X45dReply::BadBits => {
                    let mut out: Vec<BlockHeader> =
                        honest.iter().skip(first).take(n).copied().collect();
                    if let Some(last) = out.last_mut() {
                        last.bits ^= 1;
                    }
                    Ok(out)
                }
            };
            let mut calls = calls.lock().unwrap();
            calls.push((
                who,
                first as u64,
                res.as_ref()
                    .map_or(0, |v: &Vec<BlockHeader>| v.len() as u64),
            ));
            assert!(
                calls.len() <= X45D_CALL_CAP,
                "the extension asked {} times: it does not end",
                calls.len()
            );
            res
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
        let chain = Arc::clone(&self.honest);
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

/// A fresh extension over `[A..X45D_TOP)` with the first two peers and
/// the production temp-file hooks.
fn x45d_run(
    fetcher: &X45dFetcher,
    dir: &std::path::Path,
    rows: &[Checkpoint],
    policy: &PowPolicy,
    bans: &RecordBans,
) -> Result<u64, SyncError> {
    let dir = dir.to_path_buf();
    let mut persist = |batch: &[BlockHeader]| -> Result<(), String> {
        headers_dat::append_extension_records(&dir, batch).map_err(|e| e.to_string())
    };
    let mut rewind = |through: u64| -> Result<Vec<BlockHeader>, String> {
        headers_dat::rewind_extension_records(&dir, through - A + 1).map_err(|e| e.to_string())
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(extend_headers(
            fetcher,
            &endpoints()[..2],
            rows,
            A,
            X45D_TOP,
            A,
            Vec::new(),
            BlockHash::ZERO,
            X45D_TOP + 10,
            &MAINNET,
            policy,
            Params::MAINNET.genesis_hash,
            Instant::now() + std::time::Duration::from_secs(60),
            bans,
            &mut persist,
            &mut rewind,
        ))
}

/// P6-X45c fix round (X45c review C2). Hostile H poisons the cursor
/// twice in one call: each time it serves a forged, well-linked batch
/// and then yields with an empty one. Honest P1 does not know the forged
/// cursor, answers from its own chain, and its first header does not
/// link: the first time it is asked again from the row, and it serves
/// on. One ordinary failure of P1 hands the head back to H, which
/// forges on top of the honest cursor and yields again. P1's first
/// header fails to link a second time, above `A + 61`. Before, P1 was
/// banned there (24 h in production) although H had done nothing
/// bannable, nothing was taken back, and P1 could not link the third
/// time either: the call ended with the forged batch still in the temp
/// file. Now the segment is taken back again, P1 is only rotated away,
/// nobody is banned, and P1 completes the extension.
#[test]
fn x45c_an_honest_peer_is_not_banned_when_the_cursor_is_poisoned_twice() {
    use X45dReply::{Empty, Fail, Forge, Honest};
    let chain = x45d_chain(X45D_TOP + 10);
    let table = x45d_rows(&chain);
    let dir = tmp_dir("x45c-poisoned-twice");
    let bans = RecordBans::new();
    let pol = policy(&bans);
    let (h, p1) = (PEERS[0], PEERS[1]);
    let fetcher = X45dFetcher::new(
        &chain,
        &[
            (h, &[Honest, Honest, Forge, Empty, Forge, Empty], Empty),
            (p1, &[Honest, Honest, Honest, Honest, Honest, Fail], Honest),
        ],
    );
    let res = x45d_run(&fetcher, &dir, table.as_slice(), &pol, &bans);
    let calls = fetcher.calls.lock().unwrap().clone();
    assert_eq!(
        bans.taken(),
        [],
        "nobody is banned for a cursor another peer poisoned ({calls:?})"
    );
    assert_eq!(
        res.expect("the honest peer completes the extension"),
        X45D_TOP - 1
    );
    assert_eq!(
        x45b_temp(&dir),
        x45b_bytes(&chain[A as usize..X45D_TOP as usize]),
        "the temp file holds the honest records, each once"
    );
    let (h, p1) = (h.to_string(), p1.to_string());
    assert_eq!(
        calls,
        [
            // H: two honest batches, then a forged one (persisted: it
            // links and its bits are right), then it yields.
            (h.clone(), 5, 35),
            (h.clone(), 40, 35),
            (h.clone(), 75, 35),
            (h.clone(), 1, 0),
            // P1 does not know the cursor: unlinked at 110. Asked again
            // from A, it serves past everything fetched before.
            (p1.clone(), 1, 35),
            (p1.clone(), 5, 35),
            (p1.clone(), 40, 35),
            (p1.clone(), 75, 35),
            (p1.clone(), 110, 35),
            // One ordinary failure: the head goes back to H.
            (p1.clone(), 145, 0),
            // H forges on top of the honest cursor and yields.
            (h.clone(), 145, 35),
            (h.clone(), 1, 0),
            // P1: unlinked at 180, the second time. Taken back to A and
            // rotated away, not banned.
            (p1.clone(), 1, 20),
            (h, 5, 0),
            // P1 completes.
            (p1.clone(), 5, 35),
            (p1.clone(), 40, 35),
            (p1.clone(), 75, 35),
            (p1.clone(), 110, 35),
            (p1.clone(), 145, 35),
            (p1, 180, 20),
        ]
    );
}

/// P6-X45c fix round (X45c review C7, existing code). The head peer
/// serves a batch with wrong bits above `A + 60` (where the difficulty
/// window is complete and a gate failure is bad data). Before, the
/// gate's error left `extend_headers` through a `?`: the call ended at
/// once, the peer was not banned and not rotated away, and it was first
/// again on the next pass. Now it is banned at the failing height and
/// the next (honest) peer completes the extension.
#[test]
fn x45c_a_gate_failure_bans_and_rotates_the_peer() {
    use X45dReply::{BadBits, Honest};
    let chain = x45d_chain(X45D_TOP + 10);
    let table = x45d_rows(&chain);
    let dir = tmp_dir("x45c-gate");
    let bans = RecordBans::new();
    let pol = policy(&bans);
    let (h, p1) = (PEERS[0].to_string(), PEERS[1].to_string());
    let fetcher = X45dFetcher::new(&chain, &[(PEERS[0], &[Honest, Honest, BadBits], Honest)]);
    let res = x45d_run(&fetcher, &dir, table.as_slice(), &pol, &bans);
    assert_eq!(
        res.expect("the honest peer completes the extension"),
        X45D_TOP - 1
    );
    // 109 is above the no-ban zone (it ends below A + 61 = 65).
    assert_eq!(
        bans.taken(),
        [(h.clone(), 109)],
        "the peer that served the wrong bits is banned at that height"
    );
    assert_eq!(
        x45b_temp(&dir),
        x45b_bytes(&chain[A as usize..X45D_TOP as usize])
    );
    assert_eq!(
        fetcher.calls.lock().unwrap().clone(),
        [
            (h.clone(), 5, 35),
            (h.clone(), 40, 35),
            // Wrong bits at 109: nothing of this batch is persisted.
            (h, 75, 35),
            (p1.clone(), 75, 35),
            (p1.clone(), 110, 35),
            (p1.clone(), 145, 35),
            (p1, 180, 20),
        ]
    );
}

/// P6-X45c fix round (X45c review C8, existing code). In the window
/// layout the temp file was removed BEFORE the staging file was renamed
/// over `headers.dat`: a swap that failed (on Windows every one did, at
/// the directory open that followed) lost the whole fetched prefix. It
/// is now removed after the rename. Here the rename fails (`headers.dat`
/// is a directory that is not empty); the temp file is still there, and
/// the next attempt swaps it in.
#[test]
fn x45c_a_failed_swap_in_the_window_layout_keeps_the_temp_file() {
    let chain = build_chain(16);
    let dir = tmp_dir("x45c-swap-fails");
    let store = x45c_top_store(&dir, &chain);
    let current = store.dat.raw_records().to_vec();
    headers_dat::append_extension_records(&dir, &chain[A as usize..X45B_TOP as usize]).unwrap();
    let temp_before = x45b_temp(&dir);
    let dat = dir.join("headers.dat");
    let dat_before = std::fs::read(&dat).unwrap();
    std::fs::remove_file(&dat).unwrap();
    std::fs::create_dir(&dat).unwrap();
    std::fs::write(dat.join("in-the-way"), b"x").unwrap();
    let window = &chain[(A - 1) as usize..A as usize];

    let err =
        headers_dat::finish_extension(&dir, store.db(), &current, X45B_TOP - A, A - 1, window)
            .expect_err("the rename over a directory fails");
    assert!(matches!(err, rl_spv::store::StoreError::Io(_)), "{err:?}");
    assert!(
        dir.join(headers_dat::EXTEND_TMP_FILE).exists(),
        "the fetched prefix survives a failed swap"
    );
    assert_eq!(x45b_temp(&dir), temp_before);

    // The next attempt (the obstacle gone) swaps it in and only then
    // removes the temp file.
    std::fs::remove_dir_all(&dat).unwrap();
    std::fs::write(&dat, &dat_before).unwrap();
    headers_dat::finish_extension(&dir, store.db(), &current, X45B_TOP - A, A - 1, window).unwrap();
    assert_eq!(
        std::fs::read(&dat).unwrap(),
        expected_final_bytes(&chain[(A - 1) as usize..X45B_TOP as usize], &current),
        "window ++ prefix ++ current"
    );
    assert!(!dir.join(headers_dat::EXTEND_TMP_FILE).exists());
    assert!(!dir.join(headers_dat::EXTEND_FINAL_FILE).exists());
}

// ---- P6-X45d (X45c-d1 review C4 + C1): the swap commits its base last ----

/// Puts a non-empty directory where `headers.dat` was, so a rename over
/// it fails; returns the dat's bytes for [`x45d_unblock_the_dat`].
fn x45d_block_the_dat(dir: &std::path::Path) -> Vec<u8> {
    let dat = dir.join("headers.dat");
    let before = std::fs::read(&dat).unwrap();
    std::fs::remove_file(&dat).unwrap();
    std::fs::create_dir(&dat).unwrap();
    std::fs::write(dat.join("in-the-way"), b"x").unwrap();
    before
}

fn x45d_unblock_the_dat(dir: &std::path::Path, bytes: &[u8]) {
    let dat = dir.join("headers.dat");
    std::fs::remove_dir_all(&dat).unwrap();
    std::fs::write(&dat, bytes).unwrap();
}

/// The store is based at `base`, ends at `tip`, and every record sits at
/// its chain height.
fn x45d_assert_heights(store: &mut Store, chain: &[BlockHeader], base: u64, tip: u64) {
    assert_eq!(store.dat.base_height(), base, "base");
    assert_eq!(store.dat.tip_height(), Some(tip), "tip");
    for h in base..=tip {
        assert_eq!(
            store.dat.read_at(h).as_ref(),
            Some(&chain[h as usize]),
            "record {h} sits at its height"
        );
    }
}

/// The meta rows a crash inside the swap leaves (raw SQL: the test plays
/// the process that died): `base_height` and the pending marker.
fn x45d_crash_meta(store: &Store, base: u64, pending: &str) {
    store
        .db()
        .execute(
            "UPDATE meta SET value = ?1 WHERE key = 'base_height'",
            [base.to_string()],
        )
        .unwrap();
    store
        .db()
        .execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [headers_dat::EXTEND_PENDING_KEY, pending],
        )
        .unwrap();
}

fn x45d_pending(store: &Store) -> bool {
    store
        .db()
        .query_row(
            "SELECT COUNT(*) FROM meta WHERE key = ?1",
            [headers_dat::EXTEND_PENDING_KEY],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
        > 0
}

/// P6-X45d (X45c-d1 review C4). The window layout committed the new base
/// BEFORE the rename: a rename that failed left the meta at `A − 1` over
/// the old dat, so a reopen put the old record 0 (the header at
/// `X45B_TOP`) at height `A − 1`. Every height was shifted, and the
/// extension was never retried (the base no longer sat above the cover).
/// The X45c test above retries with the held store, so it never saw
/// this. Now the base is committed after the rename: a REOPEN keeps the
/// old heights, the temp file still resumes, and the next attempt
/// finishes.
#[test]
fn x45d_a_failed_swap_then_a_reopen_keeps_the_heights() {
    let chain = build_chain(16);
    let dir = tmp_dir("x45d-swap-reopen");
    let store = x45c_top_store(&dir, &chain);
    let current = store.dat.raw_records().to_vec();
    headers_dat::append_extension_records(&dir, &chain[A as usize..X45B_TOP as usize]).unwrap();
    let window = &chain[(A - 1) as usize..A as usize];
    let dat_before = x45d_block_the_dat(&dir);
    let err =
        headers_dat::finish_extension(&dir, store.db(), &current, X45B_TOP - A, A - 1, window)
            .expect_err("the rename over a directory fails");
    assert!(matches!(err, rl_spv::store::StoreError::Io(_)), "{err:?}");
    assert!(!x45d_pending(&store), "a failed rename leaves no marker");
    drop(store);
    x45d_unblock_the_dat(&dir, &dat_before);

    let mut store = Store::open(&dir).expect("the store reopens after a failed swap");
    x45d_assert_heights(&mut store, &chain, X45B_TOP, 16);
    let (start, _, _) = headers_dat::read_extension_progress(&dir, A, chain[A as usize].hash())
        .unwrap()
        .expect("the fetched prefix resumes");
    assert_eq!(start, X45B_TOP, "the next pass has nothing left to fetch");

    // The next attempt, from the reopened store, finishes.
    let current = store.dat.raw_records().to_vec();
    headers_dat::finish_extension(&dir, store.db(), &current, X45B_TOP - A, A - 1, window).unwrap();
    drop(store);
    let mut store = Store::open(&dir).expect("the finished store reopens");
    x45d_assert_heights(&mut store, &chain, A - 1, 16);
    assert!(!dir.join(headers_dat::EXTEND_TMP_FILE).exists());
    assert!(!dir.join(headers_dat::EXTEND_FINAL_FILE).exists());
}

/// P6-X45d (X45c-d1 review C4), the legacy layout (no window: the temp
/// file itself is renamed over the dat). Same order, same result.
#[test]
fn x45d_a_failed_swap_in_the_legacy_layout_then_a_reopen_keeps_the_heights() {
    let chain = build_chain(16);
    let dir = tmp_dir("x45d-legacy-reopen");
    let store = x45c_top_store(&dir, &chain);
    let current = store.dat.raw_records().to_vec();
    headers_dat::append_extension_records(&dir, &chain[A as usize..X45B_TOP as usize]).unwrap();
    let dat_before = x45d_block_the_dat(&dir);
    headers_dat::finish_extension(&dir, store.db(), &current, X45B_TOP - A, A, &[])
        .expect_err("the rename over a directory fails");
    drop(store);
    x45d_unblock_the_dat(&dir, &dat_before);

    let mut store = Store::open(&dir).expect("the store reopens after a failed swap");
    x45d_assert_heights(&mut store, &chain, X45B_TOP, 16);
    let current = store.dat.raw_records().to_vec();
    headers_dat::finish_extension(&dir, store.db(), &current, X45B_TOP - A, A, &[]).unwrap();
    drop(store);
    let mut store = Store::open(&dir).expect("the finished store reopens");
    x45d_assert_heights(&mut store, &chain, A, 16);
}

/// P6-X45d (X45c-d1 review C4). A crash after the pending marker and
/// before the rename leaves the marker, the staging file and the old dat
/// under the old base. The open keeps the old base (the rename's source
/// is still there) and drops the marker; the next attempt finishes.
#[test]
fn x45d_a_crash_before_the_rename_reopens_at_the_old_base() {
    let chain = build_chain(16);
    let dir = tmp_dir("x45d-crash-before");
    let store = x45c_top_store(&dir, &chain);
    let current = store.dat.raw_records().to_vec();
    headers_dat::append_extension_records(&dir, &chain[A as usize..X45B_TOP as usize]).unwrap();
    let window = &chain[(A - 1) as usize..A as usize];
    // A failed rename writes the staging file; the marker it removed
    // is put back, as a process that died right after writing it.
    let dat_before = x45d_block_the_dat(&dir);
    headers_dat::finish_extension(&dir, store.db(), &current, X45B_TOP - A, A - 1, window)
        .expect_err("the rename over a directory fails");
    x45d_unblock_the_dat(&dir, &dat_before);
    assert!(dir.join(headers_dat::EXTEND_FINAL_FILE).exists());
    x45d_crash_meta(
        &store,
        X45B_TOP,
        &format!("{} {}", A - 1, headers_dat::EXTEND_FINAL_FILE),
    );
    drop(store);

    let mut store = Store::open(&dir).expect("the store reopens after the crash");
    x45d_assert_heights(&mut store, &chain, X45B_TOP, 16);
    assert!(!x45d_pending(&store), "the open resolves the marker");
    let current = store.dat.raw_records().to_vec();
    headers_dat::finish_extension(&dir, store.db(), &current, X45B_TOP - A, A - 1, window).unwrap();
    drop(store);
    let mut store = Store::open(&dir).unwrap();
    x45d_assert_heights(&mut store, &chain, A - 1, 16);
}

/// P6-X45d (X45c-d1 review C4). A crash after the rename and before the
/// base commit leaves the new dat, the temp file and the marker under
/// the old base. The open commits the marker's base (the rename's
/// source is gone): the heights are right, and the store is finished.
#[test]
fn x45d_a_crash_after_the_rename_reopens_at_the_new_base() {
    let chain = build_chain(16);
    let dir = tmp_dir("x45d-crash-after");
    let store = x45c_top_store(&dir, &chain);
    let current = store.dat.raw_records().to_vec();
    headers_dat::append_extension_records(&dir, &chain[A as usize..X45B_TOP as usize]).unwrap();
    let temp = x45b_temp(&dir);
    let window = &chain[(A - 1) as usize..A as usize];
    headers_dat::finish_extension(&dir, store.db(), &current, X45B_TOP - A, A - 1, window).unwrap();
    // Wind back what the swap did after its rename.
    std::fs::write(dir.join(headers_dat::EXTEND_TMP_FILE), &temp).unwrap();
    x45d_crash_meta(
        &store,
        X45B_TOP,
        &format!("{} {}", A - 1, headers_dat::EXTEND_FINAL_FILE),
    );
    drop(store);

    let mut store = Store::open(&dir).expect("the store reopens after the crash");
    x45d_assert_heights(&mut store, &chain, A - 1, 16);
    assert!(!x45d_pending(&store), "the open resolves the marker");
    drop(store);
    let mut store = Store::open(&dir).unwrap();
    x45d_assert_heights(&mut store, &chain, A - 1, 16);
}

/// P6-X45d: a marker that does not parse, or names a file other than the
/// two swap sources, is a typed error; disk data never picks the file
/// the open looks at.
#[test]
fn x45d_a_marker_naming_another_file_is_a_typed_error() {
    let chain = build_chain(16);
    let dir = tmp_dir("x45d-bad-marker");
    let store = x45c_top_store(&dir, &chain);
    for bad in [
        "3 headers.dat",
        "3 ../elsewhere",
        "x headers.dat.extend-final",
        "3",
    ] {
        x45d_crash_meta(&store, X45B_TOP, bad);
        let err = Store::open(&dir).expect_err("a bad marker fails the open");
        assert!(
            matches!(err, rl_spv::store::StoreError::MissingMeta { key } if key == headers_dat::EXTEND_PENDING_KEY),
            "{bad}: {err:?}"
        );
    }
}

/// P6-X45d (X45c-d1 review C1). Once the swap has landed and its base
/// is committed, a temp file that cannot be removed (here a directory
/// stands at its path) no longer reports the finish as failed: the
/// removal is tidying, and a leftover is handled by the next extension.
#[test]
fn x45d_a_temp_file_that_cannot_be_removed_does_not_fail_a_landed_swap() {
    let chain = build_chain(16);
    let dir = tmp_dir("x45d-remove-fails");
    let store = x45c_top_store(&dir, &chain);
    let current = store.dat.raw_records().to_vec();
    let tmp = dir.join(headers_dat::EXTEND_TMP_FILE);
    std::fs::create_dir(&tmp).unwrap();
    std::fs::write(tmp.join("in-the-way"), b"x").unwrap();
    // A pure window rebuild (no prefix): the temp path is only removed.
    let window = &chain[(X45B_TOP - 1) as usize..X45B_TOP as usize];
    headers_dat::finish_extension(&dir, store.db(), &current, 0, X45B_TOP - 1, window)
        .expect("a landed swap is a finished one");
    drop(store);
    let mut store = Store::open(&dir).unwrap();
    x45d_assert_heights(&mut store, &chain, X45B_TOP - 1, 16);
}

// ---- P6-X82 (X45c-d1 and X45d reviews) ----

/// A peer that answers `getheaders` with at most `per_call` headers of
/// its honest chain (a slow peer's reply shape).
#[derive(Clone)]
struct X82SlowFetcher {
    honest: Arc<Vec<BlockHeader>>,
    per_call: usize,
    cap: usize,
    calls: Arc<Mutex<Vec<(String, u64, u64)>>>,
}

impl X82SlowFetcher {
    fn new(chain: &[BlockHeader], per_call: usize, cap: usize) -> Self {
        Self {
            honest: Arc::new(chain.to_vec()),
            per_call,
            cap,
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl SegmentFetcher for X82SlowFetcher {
    fn fetch_headers<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        locator: BlockHash,
        _start_height: u64,
        max: usize,
        _stop: BlockHash,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<BlockHeader>, SyncError>> + Send + 'a>>
    where
        Self: 'a,
    {
        let who = format!("{}:{}", endpoint.host, endpoint.port);
        let honest = Arc::clone(&self.honest);
        let n = self.per_call.min(max);
        let cap = self.cap;
        let calls = Arc::clone(&self.calls);
        Box::pin(async move {
            let known = honest.iter().position(|h| h.hash() == locator);
            let first = known.map_or(0, |i| i + 1);
            let n_headers = honest.iter().skip(first).take(n).count();
            let res = Ok(honest.iter().skip(first).take(n).copied().collect());
            let mut calls = calls.lock().unwrap();
            calls.push((who, first as u64, n_headers as u64));
            assert!(
                calls.len() <= cap,
                "the extension asked {} times: it does not end",
                calls.len()
            );
            res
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
        let chain = Arc::clone(&self.honest);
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

/// A fresh extension over `[A..X45D_TOP)` with the first two peers and
/// the production temp-file hooks (the [`x45d_run`] shape).
fn x82_run(
    fetcher: &X82SlowFetcher,
    dir: &std::path::Path,
    rows: &[Checkpoint],
    policy: &PowPolicy,
    bans: &RecordBans,
) -> Result<u64, SyncError> {
    let dir = dir.to_path_buf();
    let mut persist = |batch: &[BlockHeader]| -> Result<(), String> {
        headers_dat::append_extension_records(&dir, batch).map_err(|e| e.to_string())
    };
    let mut rewind = |through: u64| -> Result<Vec<BlockHeader>, String> {
        headers_dat::rewind_extension_records(&dir, through - A + 1).map_err(|e| e.to_string())
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(extend_headers(
            fetcher,
            &endpoints()[..2],
            rows,
            A,
            X45D_TOP,
            A,
            Vec::new(),
            BlockHash::ZERO,
            X45D_TOP + 10,
            &MAINNET,
            policy,
            Params::MAINNET.genesis_hash,
            Instant::now() + std::time::Duration::from_secs(60),
            bans,
            &mut persist,
            &mut rewind,
        ))
}

/// P6-X82 (X45c-d1 review C1). H serves two linked batches, then answers
/// a follow-up from its own genesis: its first header does not link to
/// the cursor H ITSELF just served. A cursor poisoned by ANOTHER peer is
/// never bannable (X45c C2: the suspect peer cannot know a foreign
/// cursor) — but a peer that contradicts a record it stood behind serves
/// bad data: ban it at the failing height (75, above `A + 61`). Rewound
/// to the row and asked again once, it serves the honest chain on and
/// completes the extension.
#[test]
fn x82_a_peer_that_poisons_its_own_cursor_is_banned() {
    use X45dReply::{Honest, Unlinked};
    let chain = x45d_chain(X45D_TOP + 10);
    let table = x45d_rows(&chain);
    let dir = tmp_dir("x82-own-cursor");
    let bans = RecordBans::new();
    let pol = policy(&bans);
    let h = PEERS[0];
    let fetcher = X45dFetcher::new(&chain, &[(h, &[Honest, Honest, Unlinked], Honest)]);
    let res = x45d_run(&fetcher, &dir, table.as_slice(), &pol, &bans);
    let calls = fetcher.calls.lock().unwrap().clone();
    assert_eq!(
        res.expect("the peer completes after its own cursor is re-asked"),
        X45D_TOP - 1
    );
    assert_eq!(
        bans.taken(),
        [(h.to_string(), 75)],
        "a first header unlinked to the peer's own cursor is bad data (75 >= A + 61; {calls:?})"
    );
    assert_eq!(
        x45b_temp(&dir),
        x45b_bytes(&chain[A as usize..X45D_TOP as usize]),
        "the temp file holds the honest records, each once"
    );
    assert_eq!(
        calls,
        [
            (h.to_string(), 5, 35),
            (h.to_string(), 40, 35),
            // Unlinked at 75 against its own cursor: banned, taken back
            // to A, asked again (its first excuse).
            (h.to_string(), 75, 35),
            (h.to_string(), 5, 35),
            (h.to_string(), 40, 35),
            (h.to_string(), 75, 35),
            (h.to_string(), 110, 35),
            (h.to_string(), 145, 35),
            (h.to_string(), 180, 20),
        ],
        "asked again from the row, the peer completes"
    );
}

/// P6-X82 (X45c-d1 review C5). Both peers answer with a single header
/// per call (a slow reply). A reply of one header that does not reach
/// the segment's end must yield the head to the next peer: before, the
/// first peer held the head for the whole pass (195 single-header calls
/// from the same endpoint); now the two alternate, and neither is
/// rotated away for good (each takes turns again and again).
#[test]
fn x82_single_header_replies_yield_the_head() {
    let chain = x45d_chain(X45D_TOP + 10);
    let table = x45d_rows(&chain);
    let dir = tmp_dir("x82-slow");
    let bans = RecordBans::new();
    let pol = policy(&bans);
    let fetcher = X82SlowFetcher::new(&chain, 1, 400);
    let res = x82_run(&fetcher, &dir, table.as_slice(), &pol, &bans);
    assert_eq!(
        res.expect("two slow peers complete the extension"),
        X45D_TOP - 1
    );
    assert_eq!(bans.taken(), [], "slow replies are not bad data");
    let calls = fetcher.calls.lock().unwrap().clone();
    // Record A (the anchor) is already stored: the pass fetches
    // A+1..=X45D_TOP-1, one header per call.
    let total = (X45D_TOP - A - 1) as usize;
    assert_eq!(calls.len(), total, "one header per call");
    for (i, (who, _, n)) in calls.iter().enumerate() {
        assert_eq!(*n, 1, "call {i}: a single-header reply");
        if i > 0 {
            assert_ne!(who, &calls[i - 1].0, "call {i}: the head changed");
        }
    }
    let (h, p1) = (PEERS[0].to_string(), PEERS[1].to_string());
    // Strict alternation from the first peer: it makes one call more
    // than its rival (195 = 98 + 97) — neither is rotated away for
    // good, the first slow peer takes turns again and again.
    assert_eq!(
        calls.iter().filter(|c| c.0 == h).count(),
        total / 2 + total % 2,
        "the first slow peer takes turns again (never rotated away for good)"
    );
    assert_eq!(calls.iter().filter(|c| c.0 == p1).count(), total / 2);
    assert_eq!(
        x45b_temp(&dir),
        x45b_bytes(&chain[A as usize..X45D_TOP as usize]),
        "the temp file holds the honest records, each once"
    );
}

/// P6-X82 (X45c-d1 review C4). A resume looks past record 0: a middle
/// record that does not link to its predecessor (a torn write, or a
/// rewrite) is not resumed into — the fetch would start from a cursor
/// the chain no longer holds. The temp file is deleted and the
/// extension starts fresh at the anchor.
#[test]
fn x82_a_resumed_temp_file_with_a_broken_middle_record_is_not_resumed() {
    let chain = build_chain(16);
    let dir = tmp_dir("x82-broken-middle");
    // Honest records 4..=10, but the slot at height 7 holds the header
    // at 8 (its prev_block names 7, not 6): a break in the middle.
    let mut recs = chain[A as usize..=10].to_vec();
    recs[7 - A as usize] = chain[8];
    headers_dat::append_extension_records(&dir, &recs).unwrap();
    let res = headers_dat::read_extension_progress(&dir, A, chain[A as usize].hash()).unwrap();
    assert!(
        res.is_none(),
        "a broken middle record is not resumed: {res:?}"
    );
    assert!(
        !dir.join(headers_dat::EXTEND_TMP_FILE).exists(),
        "the file is deleted"
    );
}

/// P6-X82 (X45d review C5). The pending marker records how many records
/// the new dat holds. When the rename's source is gone but the dat does
/// not hold that many records, the rename did not land on THIS dat
/// (something else sits in its place): the old base stays, the marker
/// drops, and the open succeeds. Before, the marker's base was committed
/// over whatever the dat held.
#[test]
fn x82_a_marker_whose_record_count_does_not_match_the_dat_keeps_the_old_base() {
    let chain = build_chain(16);
    let dir = tmp_dir("x82-count-mismatch");
    let store = x45c_top_store(&dir, &chain);
    // A process that died mid-swap: its marker says the new dat holds
    // 13 records; the on-disk dat holds 5 (the swap's rename never
    // landed on this dat).
    x45d_crash_meta(
        &store,
        X45B_TOP,
        &format!(
            "{} {} {}",
            A,
            headers_dat::EXTEND_FINAL_FILE,
            X45B_TOP - A + 5
        ),
    );
    drop(store);
    let mut store = Store::open(&dir).expect("the store reopens");
    x45d_assert_heights(&mut store, &chain, X45B_TOP, 16);
    assert!(!x45d_pending(&store), "the marker is dropped");
}

/// P6-X82 (X45d: missing test). A pending marker that names the LEGACY
/// swap source (the temp file itself, renamed over the dat) is resolved
/// the same way: source still there means the rename never landed — the
/// old base stays, the marker drops, and the fetched prefix resumes.
#[test]
fn x82_a_legacy_marker_with_its_source_present_keeps_the_old_base() {
    let chain = build_chain(16);
    let dir = tmp_dir("x82-legacy-present");
    let store = x45c_top_store(&dir, &chain);
    headers_dat::append_extension_records(&dir, &chain[A as usize..X45B_TOP as usize]).unwrap();
    // A process that died right after writing the marker (two fields,
    // the layout before the record count was recorded).
    x45d_crash_meta(
        &store,
        X45B_TOP,
        &format!("{} {}", X45B_TOP - A, headers_dat::EXTEND_TMP_FILE),
    );
    drop(store);
    let mut store = Store::open(&dir).expect("the store reopens");
    x45d_assert_heights(&mut store, &chain, X45B_TOP, 16);
    assert!(!x45d_pending(&store), "the marker is resolved");
    let (start, _, _) = headers_dat::read_extension_progress(&dir, A, chain[A as usize].hash())
        .unwrap()
        .expect("the fetched prefix resumes");
    assert_eq!(start, X45B_TOP);
}

/// P6-X82 (X45d: missing test). A leftover pending marker may not
/// survive a cold open: `open_cold` sets the base itself, so the marker
/// is dropped (X45d did this; pin it).
#[test]
fn x82_a_leftover_marker_does_not_survive_a_cold_open() {
    let chain = build_chain(16);
    let dir = tmp_dir("x82-cold-marker");
    let store = x45c_top_store(&dir, &chain);
    x45d_crash_meta(
        &store,
        X45B_TOP,
        &format!("{} {}", X45B_TOP - A, headers_dat::EXTEND_FINAL_FILE),
    );
    drop(store);
    let mut store = Store::open_cold(&dir, X45B_TOP).expect("the cold open");
    assert!(!x45d_pending(&store), "the marker is dropped");
    x45d_assert_heights(&mut store, &chain, X45B_TOP, 16);
}

/// P6-X82 (X45d: missing test). A crash between the base commit and the
/// marker delete leaves both under the NEW base: the reopen resolves the
/// marker idempotently (the same base is committed again) and drops it.
#[test]
fn x82_a_crash_between_the_base_commit_and_the_marker_delete_reopens() {
    let chain = build_chain(16);
    let dir = tmp_dir("x82-commit-crash");
    let store = x45c_top_store(&dir, &chain);
    let current = store.dat.raw_records().to_vec();
    headers_dat::append_extension_records(&dir, &chain[A as usize..X45B_TOP as usize]).unwrap();
    headers_dat::finish_extension(&dir, store.db(), &current, X45B_TOP - A, A, &[]).unwrap();
    // The swap landed and its base is committed; the process died before
    // dropping the marker (three fields, the new layout: the new dat
    // holds 13 records).
    x45d_crash_meta(
        &store,
        A,
        &format!(
            "{} {} {}",
            A,
            headers_dat::EXTEND_TMP_FILE,
            X45B_TOP - A + 5
        ),
    );
    drop(store);
    let mut store = Store::open(&dir).expect("the store reopens");
    x45d_assert_heights(&mut store, &chain, A, 16);
    assert!(!x45d_pending(&store), "the marker is dropped");
    drop(store);
    let mut store = Store::open(&dir).expect("a second reopen");
    x45d_assert_heights(&mut store, &chain, A, 16);
}

/// P6-X82 (X45d: missing test). A pending marker and an armed prune
/// sidecar left by one crash are both resolved by the next open: the
/// marker resolves first (it decides which layout the dat holds), then
/// the stale sidecar (its old base no longer matches the store's base)
/// is dropped.
#[test]
fn x82_a_marker_and_a_stale_prune_sidecar_are_both_resolved() {
    let chain = build_chain(16);
    let dir = tmp_dir("x82-sidecar");
    let store = x45c_top_store(&dir, &chain);
    let current = store.dat.raw_records().to_vec();
    headers_dat::append_extension_records(&dir, &chain[A as usize..X45B_TOP as usize]).unwrap();
    headers_dat::finish_extension(&dir, store.db(), &current, X45B_TOP - A, A, &[]).unwrap();
    // A prune armed while the store sat at the pre-extension base
    // (stale now: the base moved), and the swap's marker, whose source
    // is gone.
    std::fs::write(
        dir.join(rl_spv::store::prune::PRUNE_PENDING_FILE),
        format!("{}\n{}\n{}", X45B_TOP, X45B_TOP + 2, 5),
    )
    .unwrap();
    x45d_crash_meta(
        &store,
        A,
        &format!(
            "{} {} {}",
            A,
            headers_dat::EXTEND_TMP_FILE,
            X45B_TOP - A + 5
        ),
    );
    drop(store);
    let mut store = Store::open(&dir).expect("the store reopens");
    x45d_assert_heights(&mut store, &chain, A, 16);
    assert!(!x45d_pending(&store), "the marker is resolved");
    assert!(
        !dir.join(rl_spv::store::prune::PRUNE_PENDING_FILE).exists(),
        "the stale sidecar is dropped"
    );
}

// ------------------------------------------------------------- P6-X82b

/// P6-X82b (X82 review F1). A cold open killed between seeding the
/// checkpoint rows and writing `base_height` leaves a store with all
/// rows and no base — and no dat either, because the cold open's
/// `HeadersDat::open` ran last. The header run must cold-open it:
/// before, the shape surfaced as a plain store error and no product
/// path repaired it (the user would have to delete the chain folder).
#[test]
fn x82b_rows_without_a_base_and_no_dat_cold_open_in_the_header_run() {
    let chain = build_chain(16);
    let dir = tmp_dir("x82b-no-base-no-dat");
    let store = x45c_top_store(&dir, &chain);
    // The kill: the rows are seeded, the base write never happened.
    store
        .db()
        .execute("DELETE FROM meta WHERE key = 'base_height'", ())
        .unwrap();
    drop(store);
    std::fs::remove_file(dir.join("headers.dat")).unwrap();
    let store = header_run_store(&dir, X45B_TOP)
        .expect("rows without a base (and no dat) are uninitialised: the cold open runs");
    assert_eq!(
        store.dat.base_height(),
        X45B_TOP,
        "the cold base is written"
    );
    assert_eq!(store.dat.len(), 0, "a fresh dat; the driver refills it");
}

/// P6-X82b (X82 review F1). The same rows-without-a-base shape WITH
/// records in the dat is NOT uninitialised: a live store lost its base
/// row, and a cold open would stamp a fresh base over its records. The
/// error is surfaced, and nothing is written.
#[test]
fn x82b_rows_without_a_base_and_records_in_the_dat_are_not_stamped_over() {
    let chain = build_chain(16);
    let dir = tmp_dir("x82b-no-base-has-dat");
    let store = x45c_top_store(&dir, &chain);
    let dat_before = std::fs::read(dir.join("headers.dat")).unwrap();
    store
        .db()
        .execute("DELETE FROM meta WHERE key = 'base_height'", ())
        .unwrap();
    drop(store);
    let err = header_run_store(&dir, X45B_TOP)
        .expect_err("records in the dat: the shape is surfaced, not stamped over");
    match err {
        rl_spv::live::LiveError::Store(msg) => {
            assert!(
                msg.contains("base_height"),
                "the missing-base error surfaces: {msg}"
            );
        }
        other => panic!("expected a surfaced store error, got {other:?}"),
    }
    assert_eq!(
        std::fs::read(dir.join("headers.dat")).unwrap(),
        dat_before,
        "the dat is untouched"
    );
    // No base was stamped: a plain open of the directory still fails
    // the same way (a stamped base would open fine).
    assert!(Store::open(&dir).is_err(), "no base was written");
}

/// P6-X82b (X82 review F2). A crash mid-swap leaves the pending marker;
/// a cleanup that then deletes the header files (but not `chain.sqlite`)
/// used to fail every open with a not-found I/O error, and nothing
/// cold-opens over it anymore (item 5). A missing dat counts as zero
/// records — a count mismatch: the old base is kept, the marker drops,
/// and the open succeeds (the dat is recreated empty; the driver
/// refills it). A marker of no records matches no missing dat either.
#[test]
fn x82b_a_pending_marker_with_a_missing_dat_keeps_the_old_base() {
    let chain = build_chain(16);
    for (tag, records) in [("13", X45B_TOP - A + 5), ("0", 0)] {
        let dir = tmp_dir(&format!("x82b-marker-no-dat-{tag}"));
        let store = x45c_top_store(&dir, &chain);
        // The process died mid-swap: the marker (three fields) says the
        // new dat holds this many records.
        x45d_crash_meta(
            &store,
            X45B_TOP,
            &format!("{} {} {}", A, headers_dat::EXTEND_FINAL_FILE, records),
        );
        drop(store);
        // The cleanup deleted the header files (the source too).
        std::fs::remove_file(dir.join("headers.dat")).unwrap();
        let store = Store::open(&dir).expect("a missing dat keeps the old base");
        assert_eq!(store.dat.base_height(), X45B_TOP, "the old base is kept");
        assert!(!x45d_pending(&store), "the marker is dropped");
        assert_eq!(store.dat.tip_height(), None, "the dat is recreated empty");
    }
}

/// P6-X82b (X82 review F4). Two behaviours with no test that fails
/// without them:
///
/// (a) A peer's first header that does not link to a cursor ANOTHER
/// peer served is not bad data (the foreign peer cannot know the
/// cursor): even above the no-ban zone it is not banned — it is asked
/// again once and completes the extension.
#[test]
fn x82b_a_first_header_that_does_not_link_to_a_foreign_cursor_is_not_banned() {
    use X45dReply::{Empty, Honest, Unlinked};
    let chain = x45d_chain(X45D_TOP + 10);
    let table = x45d_rows(&chain);
    let dir = tmp_dir("x82b-foreign-cursor");
    let bans = RecordBans::new();
    let pol = policy(&bans);
    let h = PEERS[0];
    let f = PEERS[1];
    // H serves two honest batches (the cursor stands on its own last
    // header), then yields the head with an empty reply; F's first
    // reply does not link to H's cursor (75 >= A + 61, so a ban
    // condition without the same-peer comparison would fire there).
    let fetcher = X45dFetcher::new(
        &chain,
        &[
            (h, &[Honest, Honest, Empty], Honest),
            (f, &[Unlinked], Honest),
        ],
    );
    let res = x45d_run(&fetcher, &dir, table.as_slice(), &pol, &bans);
    let calls = fetcher.calls.lock().unwrap().clone();
    assert_eq!(res.expect("the extension completes"), X45D_TOP - 1);
    assert!(
        bans.taken().is_empty(),
        "F's unlinked first header stands on H's cursor: no ban ({calls:?})"
    );
    assert_eq!(
        x45b_temp(&dir),
        x45b_bytes(&chain[A as usize..X45D_TOP as usize]),
        "the temp file holds the honest records, each once"
    );
    assert_eq!(
        calls,
        [
            (h.to_string(), 5, 35),
            (h.to_string(), 40, 35),
            (h.to_string(), 75, 0),
            // F's first header does not link to H's cursor: a foreign
            // cursor is not F's bad data — no ban, asked again once.
            (f.to_string(), 75, 35),
            (f.to_string(), 5, 35),
            (f.to_string(), 40, 35),
            (f.to_string(), 75, 35),
            (f.to_string(), 110, 35),
            (f.to_string(), 145, 35),
            (f.to_string(), 180, 20),
        ],
        "F is asked again once and completes the extension"
    );
}

/// P6-X82b (X82 review F4). Item 6 makes the marker's delete
/// best-effort; this test makes it FAIL (a trigger on `meta` that
/// raises on every delete) and pins the open's behaviour: the open
/// still succeeds, the leftover marker survives, and the next open
/// resolves it to the same base. Re-adding the `?` to the drop fails
/// the first open.
#[test]
fn x82b_a_failed_marker_delete_still_reopens_to_the_same_base() {
    let chain = build_chain(16);
    let dir = tmp_dir("x82b-del-fail");
    let store = x45c_top_store(&dir, &chain);
    // The swap's source is still present: the rename never landed (the
    // old base stays).
    headers_dat::append_extension_records(&dir, &chain[A as usize..X45B_TOP as usize]).unwrap();
    x45d_crash_meta(
        &store,
        X45B_TOP,
        &format!("{} {} {}", A, headers_dat::EXTEND_TMP_FILE, X45B_TOP - A),
    );
    // Now the marker's best-effort drop fails.
    store
        .db()
        .execute(
            "CREATE TRIGGER meta_no_delete AFTER DELETE ON meta \
             BEGIN SELECT RAISE(ABORT, 'no delete'); END;",
            (),
        )
        .unwrap();
    drop(store);
    let mut store = Store::open(&dir).expect("a failed marker drop does not fail the open");
    x45d_assert_heights(&mut store, &chain, X45B_TOP, 16);
    assert!(x45d_pending(&store), "the marker survives the failed drop");
    // The leftover marker resolves to the same base on the next open.
    store
        .db()
        .execute("DROP TRIGGER meta_no_delete", ())
        .unwrap();
    drop(store);
    let mut store = Store::open(&dir).expect("the leftover marker re-resolves");
    x45d_assert_heights(&mut store, &chain, X45B_TOP, 16);
    assert!(!x45d_pending(&store), "the marker is dropped");
}
