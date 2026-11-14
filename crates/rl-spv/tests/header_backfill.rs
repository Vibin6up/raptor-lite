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

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rl_p2p::peer::transport::Endpoint;
use rl_primitives::block::{BlockHash, BlockHeader};
use rl_primitives::encoding::Encodable;
use rl_primitives::network::{Chain, Params};
use rl_spv::live::{LiveNet, extend_headers};
use rl_spv::params::MAINNET;
use rl_spv::pow::HeaderMeta;
use rl_spv::pow::pool::{AuditPool, pool_size};
use rl_spv::pow::verify::{PeerBanHook, PolicyEngine, PowHasher, PowPolicy};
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
    // Close truncates the file to the real record count (open_cold
    // pre-grows 1024 records of headroom; a reopen derives the count
    // from the file size, so the flush is the crash-safety contract).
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
/// be resumed: a typed corrupt-record error, the fresh start proceeds.
#[test]
fn a_foreign_temp_file_is_not_resumed() {
    let chain = build_chain(TIP);
    let dir = tmp_dir("foreign");
    drop(b_store(&dir, &chain));
    // A temp file whose record 0 is NOT the anchor (another extension's
    // leftover, e.g. from a store with a different base).
    headers_dat::append_extension_records(&dir, &chain[(A + 1) as usize..(A + 3) as usize])
        .unwrap();
    let err = headers_dat::read_extension_progress(&dir, A, chain[A as usize].hash()).unwrap_err();
    assert!(matches!(
        err,
        rl_spv::store::StoreError::CorruptRecord { .. }
    ));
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
