//! The sync driver (P2-A5-1) — PLAN §5.2 step 3, §5.4, §5.13.
//!
//! The driver takes an A2 [`Store`] (header persistence), network parameters
//! (A3), an A4 [`PowPolicy`] (tip-window gate + background audit pool), and a
//! [`SegmentFetcher`] (production: [`super::fetch::TcpSegmentFetcher`] over A1's
//! transport; tests: stubs).
//!
//! Run flow ([`SyncDriver::run`]):
//!
//! 1. **Cold start** — resolve the base checkpoint (mode-dependent: newest
//!    embedded checkpoint for a new wallet, checkpoint ≤ B−1 day for a
//!    birthday restore, explicit base otherwise) and fetch its header via
//!    `getdata`; it becomes record 0 at `base_height`. A non-empty store
//!    resumes from `resume_from`.
//! 2. **Segmented download** — each segment runs from the current local tip
//!    to the next embedded checkpoint (or the agreed target), and
//!    P6-F014a splits the segments across the handshaken peers: up to
//!    [`LANE_CAP`] parallel lanes (one per peer, round-robin over the
//!    segments) fetch them at once. Batches of ≤
//!    [`super::fetch::MAX_HEADERS_RESULTS`] (2000) headers per `getheaders`
//!    reply use the `getheaders` locator = segment start / current cursor
//!    hash: the caller hands the driver its peers pre-sorted by measured
//!    handshake time (P4-G-F3 decision 1) and each lane starts at its slot
//!    in that order; within a lane a batch not complete in
//!    [`BATCH_FETCH_TIMEOUT`] (5 s) demotes that peer (to the back of the
//!    lane's own order), an empty reply / fetch error / failed batch moves
//!    the segment's remainder to another peer, and a full rotation of empty
//!    replies at a cursor lowers the target to the network tip (P4F-10
//!    decision 2, generalized: the effective tip may sit above the
//!    pre-download local tip). The buffered segments verify **before**
//!    anything is appended, in segment order — linkage against the previous
//!    segment's tail, then the A4 gate (pre-checkpoint: linkage+DGW;
//!    post-checkpoint per policy; the batch's TipWindow headers get full
//!    GhostRider PoW synchronously — parallel on at most eight threads,
//!    ADR-0002 — others are queued to the background pool) — so a corrupt
//!    segment never lands in the store. A segment that completes must end
//!    exactly at the next checkpoint hash; otherwise the serving peer is
//!    banned and the segment is refetched whole from the next non-banned
//!    peer.
//! 3. **Audit drain** — the background audits queued this run are released
//!    to the pool only once the download is done (the tip window has passed
//!    its synchronous gate — P4-G-F3 decision 2), then collected: the
//!    policy's ban hook fires for each failure. A failure means the store's tip
//!    sits over a bad-PoW header: roll it back below the lowest failed
//!    height (`Store::truncate_below`; the base record survives) and end the
//!    pass not-synced, so the next pass refetches the range from a peer that
//!    was not banned (A5-1-ER F3).
//! 4. **Tip agreement** (§5.13) — re-decide with the announced tips; a
//!    disagreement raises warnings and fetches headers from 2 more peers.
//! 5. **Flush** — `Store::close()` (flush + WAL checkpoint); report a
//!    [`SyncReport`].
//!
//! The run also persists the honest `pow_verified_through` mark (P3-H3,
//! meta `pow_audited_through`): the highest stored height whose whole prefix
//! is PoW-verified — through a background audit that settled or the
//! synchronous tip-window gate that ran when the storing run held it
//! (P4F-19: a prior run's wider window is never trusted as-is, so its
//! headers re-audit when a later run starts with an unfinished gap) — and
//! headers at or below the newest checkpoint count as verified. Audits the
//! drain left unfinished pin the mark below their lowest height; the next
//! run requeues the stored headers above the mark (its step 3b) and the
//! mark advances. A header whose audit already settled, but is not yet
//! collected, is not queued again (P6-X66).
//!
//! **Tip-height semantics** (operator note 2026-10-29; the owner's 11-08
//! decision): `SyncContext.tip_height` is the best-known *network* height —
//! the consensus height once tip agreement reaches consensus, otherwise
//! the *lower quartile* of the per-peer announced heights (ascending, one
//! entry per peer, index `(n − 1) / 4` — n ≤ 4 keeps the lowest) capped by
//! the run's quorum target. A quarter of the peers may lag or announce 0
//! without collapsing the window. Erring low only costs speed; erring high
//! would let the real last 720 headers skip the synchronous check before
//! "synced" — and the quartile reaches above the real tip only when more
//! than three quarters of the connected peers announce it. The local
//! store's tip is never passed to the policy.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use rl_p2p::peer::manager::BadData;
use rl_p2p::peer::transport::Endpoint;
use rl_primitives::block::{BlockHash, BlockHeader};

use crate::params::NetworkParams;
use crate::pow::HeaderMeta;
use crate::pow::pool::AuditItem;
use crate::pow::verify::{
    AuditSummary, HeaderClass, PowHasher, PowPolicy, SyncBatchItem, SyncContext, header_bytes,
};
use crate::store::checkpoints::{Checkpoint, CheckpointTable};
use crate::store::headers_dat::{get_meta, set_meta};
use crate::store::store::Store;

use super::fetch::{MAX_HEADERS_RESULTS, TcpSegmentFetcher};
use super::progress::{SyncPhase, SyncProgress};
use super::tip_agreement::{MIN_TIP_PEERS, PeerTip, TipAgreement, TipDecision};

/// P4F-18: the production audit-drain wait cap. P4-G-F2 made the drain wait
/// zero so `synced` blocks on the tip window only — but the pool keeps
/// hashing after the run returns only while *this* process lives: a
/// one-shot `rl-cli sync` exits with its unsettled audits, so the
/// persisted `pow_audited_through` mark never advanced across runs
/// (P4F-T1 measured it: at chain 872, 24 syncs, mark stuck at 0, rows
/// Confirmed forever in mainnet mode). Production now waits up to this
/// cap (or less, when the run's deadline is nearer): the mainnet backlog
/// (~6.3 k headers past the checkpoint) settles in well under the cap on
/// this host's 30-thread pool (~680–764 hashes/s, P4F-T1's bench), so a
/// single run converges the mark; on slower machines it lags and later
/// runs catch up (decision 3) without ever breaking the one-shot < 15 s
/// mainnet-ro target (worst case ≈ observed 10.1 s base + 4 s).
const AUDIT_DRAIN_CAP: Duration = Duration::from_secs(4);

/// Real GhostRider hasher wrapping `rl_ghostrider::pow_hash`.
#[derive(Debug, Clone, Copy, Default)]
pub struct GhostRiderHasher;

impl PowHasher for GhostRiderHasher {
    fn pow_hash(&self, header: &[u8; 80]) -> [u8; 32] {
        *rl_ghostrider::pow_hash(header).inner()
    }

    fn rest(&self) {
        rl_ghostrider::release_buffer();
    }
}

/// A ban request produced when a serving peer fails the sync gate
/// (nBits in order, the tip-window PoW on up to eight threads —
/// `verify_batch_sync`). The policy's own ban hook already fires
/// for background-pool failures; these are collected here so the probe (or a
/// wallet) can apply them to the `PeerManager` after the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingBan {
    /// The offending peer.
    pub endpoint: Endpoint,
    /// The reason in [`BadData`]'s stable string form.
    pub reason: BadData,
}

/// Collected bans (deduplicated by endpoint).
#[derive(Debug, Clone, Default)]
pub struct PendingBans {
    entries: Vec<PendingBan>,
}

impl PendingBans {
    pub fn add(&mut self, b: PendingBan) {
        if !self.entries.iter().any(|e| e.endpoint == b.endpoint) {
            self.entries.push(b);
        }
    }

    /// All bans recorded so far.
    pub fn entries(&self) -> &[PendingBan] {
        &self.entries
    }

    /// True when nothing was recorded.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// How sync should start (PLAN §5.2 step 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncMode {
    /// New wallet: the newest embedded checkpoint (typically < 50k headers to
    /// tip).
    Newest,
    /// Restore-with-birthday: the newest embedded checkpoint whose timestamp
    /// is ≤ `birthday_unix` − 1 day (falls back to genesis if none).
    Birthday(u64),
    /// An explicit base height; 0 starts from genesis. (Regtest, tests.)
    Base(u64),
}

/// A typed sync failure (library code: no panics on peer data).
#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("no peers available")]
    NoPeers,
    #[error("cannot resolve sync base: {0}")]
    Base(String),
    #[error("resume height {0} is below the sync base")]
    ResumeBelowBase(u64),
    #[error("connect {endpoint}: {reason}")]
    Connect { endpoint: String, reason: String },
    #[error("handshake with {endpoint}: {reason}")]
    Handshake { endpoint: String, reason: String },
    #[error("getheaders from {endpoint}: {reason}")]
    GetHeaders { endpoint: String, reason: String },
    #[error("fetch block {hash}: {reason}")]
    FetchBlock { hash: String, reason: String },
    #[error(
        "linkage broken at height {height} (peer {endpoint}): expected parent {expected}, got {actual}"
    )]
    Linkage {
        endpoint: String,
        height: u64,
        expected: String,
        actual: String,
    },
    #[error("gate rejected the peer's header at height {height}: {reason}")]
    Gate { height: u64, reason: String },
    #[error("segment completed but ended at {actual}, expected checkpoint {expected}")]
    SegmentMismatch { expected: String, actual: String },
    #[error("no peer could produce a segment ending at {expected}")]
    NoSegment { expected: String },
    /// A frame could not be constructed or decoded.
    #[error("framing: {0}")]
    Frame(#[from] rl_p2p::framing::FrameError),
    #[error("store: {0}")]
    Store(String),
    #[error("deadline exceeded before sync completed")]
    Deadline,
}

/// Peer-side header fetching. Implemented by [`super::fetch::TcpSegmentFetcher`]
/// over A1's transport and by test stubs.
pub trait SegmentFetcher: Send + Sync {
    /// Fetch up to `max` headers whose parent chain starts at `locator`
    /// (the cursor: parent hash of the header at `start_height`). `stop` is
    /// the hash the peer should stop at (a segment's next checkpoint), or
    /// [`BlockHash::ZERO`] for "no stop" (the peer sends up to its tip).
    ///
    /// Returns fewer than `max` when the peer has nothing more (it is behind
    /// our cursor).
    fn fetch_headers<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        locator: BlockHash,
        start_height: u64,
        max: usize,
        stop: BlockHash,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<BlockHeader>, SyncError>> + Send + 'a>>
    where
        Self: 'a;

    /// Fetch one block by hash and return its header (cold-start base).
    fn fetch_block_header<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        hash: BlockHash,
    ) -> Pin<Box<dyn Future<Output = Result<BlockHeader, SyncError>> + Send + 'a>>
    where
        Self: 'a;

    /// Total wire bytes seen so far (0 for test stubs).
    fn bytes_fetched(&self) -> u64 {
        0
    }
}

/// Outcome of one [`SyncDriver::run`].
#[derive(Debug, Clone)]
pub struct SyncReport {
    /// Progress snapshot at the end of the run (phase/height/target/peers/
    /// eta + cumulative `phase_events`).
    pub progress: SyncProgress,
    /// Final tip-agreement decision (§5.13).
    pub decision: TipDecision,
    /// Bans collected during the run (sync-gate failures; pool failures go
    /// through the policy's ban hook instead).
    pub bans: PendingBans,
    /// Background-audit result at the drain (PLAN §5.5; P3-H2 — feeds
    /// P3-H3's honest `pow_verified_through`).
    pub audit: AuditSummary,
    /// The honest PoW-verification bound this run persisted (P3-H3): the
    /// highest stored height whose whole prefix passed the synchronous
    /// tip-window PoW gate or a completed background audit (headers at or
    /// below the newest checkpoint count as verified). Sits below the run's
    /// tip when the drain left audits unfinished — the next run requeues
    /// them (run step 3b) and the mark advances.
    pub pow_audited_through: u64,
    /// Wall-clock duration of the run.
    pub duration: Duration,
}

fn ep_str(ep: &Endpoint) -> String {
    format!("{}:{}", ep.host, ep.port)
}

/// P4-G-F3 decision 1: a header batch (or the cold-start base header) whose
/// fetch is not complete within this time is re-requested from the next
/// peer; the slow peer moves to the back of the run's peer order.
const BATCH_FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// P6-F014a: how many peers fetch header segments at once (finding 014
/// item 1: "split the checkpoint segments across the handshaken peers
/// (4-8 lanes)"). More lanes than peers never helps, so the lane count is
/// the peer count capped here.
const LANE_CAP: usize = 8;

/// A batch that timed out on the head peer moves that peer to the back of
/// the run's peer order (fastest handshake first; the relative order of the
/// rest is kept) and the pick stays put, so the *next* batch goes to the
/// next-fastest peer.
fn demote(order: &mut Vec<Endpoint>, head: &mut usize) {
    let e = order.remove(*head);
    order.push(e);
    if *head == order.len().saturating_sub(1) {
        *head = 0;
    }
}

/// Advance the pick to the next peer (empty reply, fetch error, or a banned
/// batch — the batch is re-requested from a different peer).
fn rotate(head: &mut usize, len: usize) {
    *head = (*head + 1) % len;
}

/// Move each demoted endpoint to the back of the run's serve order
/// (P4F-10, Fable F015): a lone outlier above the quorum target cannot be
/// the tip, so it stops leading the fetch rotation for the rest of the run.
/// The relative order of everyone else (and of the demoted peers) is kept;
/// the pick is adjusted so it never lands on a demoted peer — a head *at*
/// one skips over it to the next peer.
fn demote_tipped(order: &mut Vec<Endpoint>, head: &mut usize, demoted: &[Endpoint]) {
    for d in demoted {
        if let Some(pos) = order.iter().position(|e| e == d) {
            let len = order.len();
            order.remove(pos);
            // Keep the pick on the same peer it pointed at — or wrap to
            // the front when the demoted peer was the pick *and* the last
            // entry (the pick would otherwise run past the shrunk list).
            if pos == *head && pos == len - 1 {
                *head = 0;
            } else if pos < *head {
                *head -= 1;
            }
        }
        order.push(d.clone());
    }
}

/// One checkpoint-anchored piece of the run's download (P6-F014a):
/// `[start..=end]`. Every segment but the last ends at an embedded
/// checkpoint (`end_hash` is its row's hash — checked when the segment
/// completes); the last runs to the agreed target (`end_hash` zero — no
/// anchor: linkage + policy + tip agreement cover it). The parent hash of
/// the first header is always known: the pre-download store tip (first
/// segment) or a checkpoint row.
#[derive(Clone, Copy)]
struct Segment {
    start: u64,
    end: u64,
    end_hash: BlockHash,
}

/// Download state of one segment (P6-F014a): fetched-but-unverified
/// (`Downloaded` — verified + appended in segment order before it can
/// advance the store), verified + appended (`Done`), or still to fetch
/// (initial / re-fetch after a failed batch).
#[derive(Clone, Debug)]
enum SegState {
    Pending,
    Downloaded(Vec<(Endpoint, Vec<BlockHeader>)>),
    Done,
}

/// What one parallel header lane reports to the coordinator (P6-F014a).
#[derive(Default)]
struct LaneReport {
    /// Batches the lane served, in fetch order: `(segment index, serving
    /// peer, headers)`. Verification happens in the coordinator — segments
    /// in order, batches in fetch order — so the difficulty window advances
    /// exactly as the serial pass did.
    served: Vec<(usize, Endpoint, Vec<BlockHeader>)>,
    /// A full rotation of empty replies happened at this cursor (no peer
    /// has that height): the network tip is `cursor - 1`.
    empty_cursor: Option<u64>,
    /// The deadline passed or the stall cap was reached — the run fails.
    fail: Option<SyncError>,
}

/// Joins a dynamic number of lane futures in the current task. The
/// dependency allowlist is closed (no `futures` crate), so this polls each
/// not-yet-ready lane once per outer poll — the lanes overlap while the
/// coordinator awaits the last one.
struct LaneJoin<'f> {
    futs: Vec<Pin<Box<dyn Future<Output = LaneReport> + Send + 'f>>>,
    out: Vec<Option<LaneReport>>,
}

impl<'f> LaneJoin<'f> {
    fn new(futs: Vec<Pin<Box<dyn Future<Output = LaneReport> + Send + 'f>>>) -> Self {
        let mut out: Vec<Option<LaneReport>> = Vec::with_capacity(futs.len());
        out.resize_with(futs.len(), || None);
        Self { futs, out }
    }
}

impl<'f> Future for LaneJoin<'f> {
    type Output = Vec<LaneReport>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut pending = false;
        for (fut, slot) in this.futs.iter_mut().zip(this.out.iter_mut()) {
            if slot.is_some() {
                continue;
            }
            match fut.as_mut().poll(cx) {
                Poll::Ready(r) => *slot = Some(r),
                Poll::Pending => pending = true,
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(this.out.drain(..).map(|s| s.unwrap_or_default()).collect())
        }
    }
}

/// The sync driver. `F` defaults to [`TcpSegmentFetcher`]; tests substitute a
/// stub implementing [`SegmentFetcher`].
pub struct SyncDriver<F: SegmentFetcher = TcpSegmentFetcher> {
    params: NetworkParams,
    policy: PowPolicy,
    fetcher: F,
    agreement: TipAgreement,
    /// The network's genesis hash (base-0 verification).
    genesis: BlockHash,
    /// Bans collected across runs (the probe re-applies them).
    bans: PendingBans,
    /// Audit-drain wait (test seam only, P4-G-F2): production drains with
    /// **no wait** — "synced" blocks on the tip window only (PLAN §5.5,
    /// ADR-0002); the audits keep hashing in the pool past `run`'s return
    /// and the next run (a steady round) collects what settled. A test sets
    /// a bounded wait so its pool settles (early exit on idle) or a hung
    /// pool times out the drain quickly.
    drain_floor: Option<Duration>,
}

impl<F: SegmentFetcher> std::fmt::Debug for SyncDriver<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `PowPolicy` wraps an FFI hasher (no `Debug`); the rest prints.
        f.debug_struct("SyncDriver")
            .field("params", &self.params)
            .field("agreement", &self.agreement)
            .field("genesis", &self.genesis)
            .field("bans", &self.bans)
            .finish()
    }
}

impl SyncDriver<TcpSegmentFetcher> {
    /// Production constructor.
    #[must_use]
    pub fn new(
        params: NetworkParams,
        policy: PowPolicy,
        fetcher: TcpSegmentFetcher,
        genesis: BlockHash,
    ) -> Self {
        Self::with_fetcher(params, policy, fetcher, genesis)
    }
}

/// Per-segment verification inputs for [`SyncDriver::validate_batch`].
struct BatchContext {
    /// Display-order hash of the last stored header (linkage cursor).
    cursor: BlockHash,
    /// Anchor hash of the checkpoint this segment ends at (ZERO when
    /// the segment runs to the plain target — no anchor to check).
    end_hash: BlockHash,
    /// Whether this batch completes the segment at that checkpoint.
    completes: bool,
    /// Best-known network height for policy classification.
    tip_height: u64,
}

/// Per-run parameters for [`SyncDriver::run`].
#[derive(Debug)]
pub struct RunRequest<'a> {
    /// Checkpoint-table override (tests use a synthetic table); `None` uses
    /// the store's embedded table.
    pub cps_override: Option<&'a CheckpointTable>,
    /// Base resolution mode (newest checkpoint / birthday / explicit base).
    pub mode: SyncMode,
    /// For a non-empty store: the local tip to continue from (must be ≥ the
    /// base height; its record must exist).
    pub resume_from: Option<u64>,
    /// Wall-clock deadline for the whole run.
    pub deadline: Option<Instant>,
}

impl<F: SegmentFetcher> SyncDriver<F> {
    /// Build a driver over any [`SegmentFetcher`].
    #[must_use]
    pub fn with_fetcher(
        params: NetworkParams,
        policy: PowPolicy,
        fetcher: F,
        genesis: BlockHash,
    ) -> Self {
        Self {
            params,
            policy,
            fetcher,
            agreement: TipAgreement::new(MIN_TIP_PEERS),
            genesis,
            bans: PendingBans::default(),
            drain_floor: None,
        }
    }

    /// Set the audit-drain wait (test seam, P4-G-F2): production leaves the
    /// field `None` and drains **without waiting** — "synced" blocks on the
    /// tip window only; a test sets a bounded duration and the drain waits
    /// up to it for its pool to settle (early exit on idle), so e.g. a hung
    /// pool times out the drain in a few hundred ms.
    #[must_use]
    pub fn with_drain_floor(mut self, floor: Duration) -> Self {
        self.drain_floor = Some(floor);
        self
    }

    /// Override the minimum agreeing-peer count (tests).
    #[must_use]
    pub fn with_min_tip_peers(mut self, n: usize) -> Self {
        self.agreement = TipAgreement::new(n.max(1));
        self
    }

    /// The tip-agreement policy in use.
    #[must_use]
    pub fn agreement(&self) -> &TipAgreement {
        &self.agreement
    }

    /// The PoW policy (gate + background audit pool) this driver runs.
    /// The pool outlives individual `run` passes, so a caller that
    /// re-runs the driver observes its audit state through this seam.
    #[must_use]
    pub fn policy(&self) -> &PowPolicy {
        &self.policy
    }

    /// Total wire bytes read by the fetcher so far (probe reporting).
    #[must_use]
    pub fn bytes_fetched(&self) -> u64 {
        self.fetcher.bytes_fetched()
    }

    /// Bans recorded across runs so far.
    #[must_use]
    pub fn bans(&self) -> &PendingBans {
        &self.bans
    }

    fn check_deadline(&self, deadline: Option<Instant>) -> Result<(), SyncError> {
        if let Some(d) = deadline
            && Instant::now() > d
        {
            return Err(SyncError::Deadline);
        }
        Ok(())
    }

    /// Resolve the base (height, hash) for the run. The returned hash is
    /// always **display order** — the checkpoint rows (A2 table) already are;
    /// the genesis constant (`Params::genesis_hash`) is computation/wire
    /// ordered and is normalized here so every caller sees one convention
    /// (A5-1-ER F1).
    fn resolve_base(
        &self,
        mode: SyncMode,
        cps: &[Checkpoint],
    ) -> Result<(u64, BlockHash), SyncError> {
        Ok(match mode {
            SyncMode::Base(0) => (0, self.genesis),
            SyncMode::Base(h) => {
                let cp = cps
                    .iter()
                    .find(|c| c.height == h)
                    .ok_or_else(|| SyncError::Base(format!("no checkpoint at height {h}")))?;
                (cp.height, cp.hash)
            }
            SyncMode::Newest => {
                let cp = cps
                    .iter()
                    .max_by_key(|c| c.height)
                    .ok_or_else(|| SyncError::Base("no embedded checkpoints".to_string()))?;
                (cp.height, cp.hash)
            }
            SyncMode::Birthday(birthday) => {
                let cutoff = birthday.saturating_sub(86_400); // B − 1 day
                let mut best: Option<&Checkpoint> = None;
                for cp in cps {
                    if u64::from(cp.time) <= cutoff && best.is_none_or(|b2| cp.height > b2.height) {
                        best = Some(cp);
                    }
                }
                match best {
                    Some(cp) => (cp.height, cp.hash),
                    None => (0, self.genesis),
                }
            }
        })
    }

    /// Best-known network height (operator note 2026-10-29; the owner's
    /// 11-08 decision): the consensus height if tip agreement reached one,
    /// otherwise the **lower quartile** of the per-peer announced heights —
    /// sorted ascending, one entry per peer (not per distinct height),
    /// index `(n − 1) / 4`; n ≤ 4 gives the lowest, as before — capped by
    /// the run's quorum target (`decision.target`). Never the local store
    /// tip.
    ///
    /// A quarter of the peers may lag (or announce 0) without collapsing
    /// the window: with 17 peers up to four laggards keep the honest
    /// height, five drag it to theirs. Erring low only costs speed;
    /// erring high would let the real last 720 headers skip the
    /// synchronous gate — and the quartile sits above the real tip only
    /// when more than three quarters of the connected peers announce
    /// above it.
    fn net_tip(decision: &TipDecision, tips: &[PeerTip], fallback: u64) -> u64 {
        if let Some(c) = decision.consensus {
            return c;
        }
        let mut heights: Vec<u64> = tips.iter().map(|t| t.height).collect();
        heights.sort_unstable();
        let quartile = if heights.is_empty() {
            fallback // no tips: the fallback, unchanged
        } else {
            heights[(heights.len() - 1) / 4]
        };
        quartile.min(decision.target)
    }

    /// The display-order hash of the top stored header (the `getheaders`
    /// cursor).
    fn tip_hash(store: &mut Store, height: u64) -> Result<BlockHash, SyncError> {
        store
            .read_header(height)
            .map(|h| h.hash())
            .ok_or_else(|| SyncError::Store(format!("no stored header at height {height}")))
    }

    /// Verify one batch in full **before** anything is appended.
    ///
    /// `window` holds the recent [`HeaderMeta`]s (last 61 before the batch);
    /// `prefix` accumulates the verified prefix of this batch so each header's
    /// difficulty window is exactly "the 61 headers before it".
    ///
    /// The cheap per-header checks stay sequential (linkage, then the
    /// gate's nBits); the gate's tip-window GhostRider PoW runs in
    /// parallel on at most eight threads (`verify_batch_sync`, ADR-0002 —
    /// the outcome is identical to the sequential per-header gate).
    /// Audit-class headers are enqueued (collected in `audit_queue`), the
    /// serving peer's string is stamped on each item.
    fn validate_batch(
        &self,
        batch: &[BlockHeader],
        local: u64,
        ctx: &BatchContext,
        peer: &str,
        window: &mut Vec<HeaderMeta>,
        audit_queue: &mut Vec<AuditItem>,
    ) -> Result<(), SyncError> {
        let mut prefix: Vec<HeaderMeta> = Vec::with_capacity(batch.len());
        let mut priors: Vec<Vec<HeaderMeta>> = Vec::with_capacity(batch.len());
        for (i, hdr) in batch.iter().enumerate() {
            let height = local + 1 + i as u64;
            let expected_prev = if i == 0 {
                ctx.cursor
            } else {
                batch[i - 1].hash()
            };
            if hdr.prev_block != expected_prev {
                return Err(SyncError::Linkage {
                    endpoint: peer.to_string(),
                    height,
                    expected: format!("{expected_prev}"),
                    actual: format!("{}", hdr.prev_block),
                });
            }
            let mut prior: Vec<HeaderMeta> =
                Vec::with_capacity(window.len().min(61) + prefix.len());
            let wstart = window.len().saturating_sub(61);
            prior.extend_from_slice(&window[wstart..]);
            prior.extend_from_slice(&prefix);
            if prior.len() > 61 {
                let off = prior.len() - 61;
                prior.drain(0..off);
            }
            priors.push(prior);
            prefix.push(HeaderMeta {
                height,
                time: hdr.time,
                bits: hdr.bits,
            });
        }
        // Gate the whole batch at once: the cheap checks in order, the
        // tip-window PoW parallel (ADR-0002); lowest failing height is
        // reported with the same error as the sequential gate.
        let items: Vec<SyncBatchItem> = batch
            .iter()
            .zip(priors.iter())
            .map(|(hdr, prior)| SyncBatchItem {
                header: hdr,
                ctx: SyncContext {
                    params: &self.params,
                    prior,
                    tip_height: ctx.tip_height,
                },
            })
            .collect();
        // P4-G-F3 decision 3: the synchronous tip-window gate gets one
        // stderr line per batch (headers it gated, ms).
        let gate_t0 = Instant::now();
        let classes = self
            .policy
            .verify_batch_sync(&items)
            .map_err(|e| SyncError::Gate {
                height: e.height().unwrap_or(local + 1),
                reason: format!("{e}"),
            })?;
        eprintln!(
            "tip-window gate: headers={} ms={}",
            items.len(),
            gate_t0.elapsed().as_millis()
        );
        for (i, (hdr, class)) in batch.iter().zip(classes.iter()).enumerate() {
            if *class == HeaderClass::Audit {
                let height = local + 1 + i as u64;
                let bytes = header_bytes(hdr).map_err(|e| SyncError::Gate {
                    height,
                    reason: e.to_string(),
                })?;
                audit_queue.push(AuditItem {
                    height,
                    header: bytes,
                    bits: hdr.bits,
                    peer: peer.to_string(),
                });
            }
        }
        if ctx.completes {
            // The batch that completes a segment must end exactly at the
            // checkpoint anchor. (A `completes` batch is never empty — the
            // guard is defensive, not reachable on network data.)
            if let Some(last) = batch.last() {
                let actual = last.hash();
                if actual != ctx.end_hash {
                    return Err(SyncError::SegmentMismatch {
                        expected: format!("{}", ctx.end_hash),
                        actual: format!("{actual}"),
                    });
                }
            }
        }
        // All verified: commit the metas to the window. Every Audit-class
        // header stays queued — PLAN §5.5 verifies them all in the
        // background, newest first (no sampling, no truncation; Fable
        // F15 / P3-H2).
        window.extend_from_slice(&prefix);
        Ok(())
    }

    /// One full run (see module docs for the flow).
    ///
    /// * `peers` — handshaked peer endpoints, **pre-sorted fastest
    ///   handshake first** (P4-G-F3 decision 1: the caller measures each
    ///   pass's handshakes; batches are served from the head of the list).
    /// * `tips` — their announced tips (tip agreement input).
    ///
    /// Execute one sync pass (see `run_inner`).
    ///
    /// The store is closed (flush + truncate) on **every** exit — including
    /// errors — so a crashed run never leaves `headers.dat` with its
    /// pre-grown zero tail, which `HeadersDat::open` would otherwise recover
    /// as spurious records on the next open (A2's on-disk contract: file
    /// size == valid record count, enforced by `flush`'s truncation).
    pub async fn run(
        &mut self,
        store: &mut Store,
        peers: &[Endpoint],
        tips: &[PeerTip],
        req: &RunRequest<'_>,
    ) -> Result<SyncReport, SyncError> {
        let out = self.run_inner(store, peers, tips, req).await;
        let close = store.close().map_err(|e| SyncError::Store(e.to_string()));
        match (out, close) {
            (Ok(r), Ok(())) => Ok(r),
            (Err(e), _) => Err(e),
            (Ok(_), Err(e)) => Err(e),
        }
    }

    /// One full sync pass, without the closing `store.close()` (the public
    /// [`run`] guarantees it on all paths): resolve the base, cold-start the
    /// base header, tip-agree, segment-download to the agreed target, drain
    /// the audit pool, re-decide, and return the report.
    async fn run_inner(
        &mut self,
        store: &mut Store,
        peers: &[Endpoint],
        tips: &[PeerTip],
        req: &RunRequest<'_>,
    ) -> Result<SyncReport, SyncError> {
        let RunRequest {
            cps_override,
            mode,
            resume_from,
            deadline,
        } = req;
        let started = Instant::now();
        if peers.is_empty() {
            return Err(SyncError::NoPeers);
        }
        let cps: Vec<Checkpoint> = match cps_override {
            Some(t) => t.as_slice().to_vec(),
            None => store.checkpoint_table().as_slice().to_vec(),
        };

        // ---- 1. base ---------------------------------------------------
        let (base_height, base_hash) = self.resolve_base(*mode, &cps)?;
        let local_resume = resume_from.unwrap_or(base_height);
        if local_resume < base_height {
            return Err(SyncError::ResumeBelowBase(local_resume));
        }
        let cold = store.read_header(base_height).is_none();
        if !cold && local_resume != base_height {
            // Resuming: the resumed record must exist.
            if store.read_header(local_resume).is_none() {
                return Err(SyncError::Store(format!(
                    "resume height {local_resume} has no stored record"
                )));
            }
        }
        let mut local = if cold { base_height } else { local_resume };

        let mut progress = SyncProgress::new(local, local, peers.len());
        progress.transition_to(SyncPhase::ColdStart);

        // ---- 2. cold start: fetch the base header (record 0) -----------
        // P4-G-F3 decision 1: `peers` arrives pre-sorted (fastest handshake
        // first — the caller measures it each pass). The run serves fetches
        // from the head of that list; a fetch not complete in
        // `BATCH_FETCH_TIMEOUT` is re-requested from the next peer and the
        // slow peer moves to the back for the rest of the run (a successful
        // fetch keeps the head — the fastest healthy peer does the base).
        // The segmented download below (P6-F014a) starts each of its lanes
        // at its slot in this same order.
        let mut order: Vec<Endpoint> = peers.to_vec();
        let mut head = 0usize;
        if cold {
            let mut last_err: Option<SyncError> = None;
            let mut got: Option<BlockHeader> = None;
            let mut attempts = 0u32;
            while got.is_none() {
                // P4F-10 (Fable F019): the cold-start fetch honours the
                // absolute deadline too — an unresponsive base peer must
                // not burn its full 5 s timeout ladder past it (the
                // download loop's check was the only one before).
                self.check_deadline(*deadline)?;
                let ep = order[head].clone();
                attempts += 1;
                let t0 = Instant::now();
                match tokio::time::timeout(
                    BATCH_FETCH_TIMEOUT,
                    self.fetcher.fetch_block_header(&ep, base_hash),
                )
                .await
                {
                    Err(_) => {
                        eprintln!(
                            "batch: {ep} headers=1 bytes=0 ms={} (base-header fetch timed \
                             out — {ep} moved to the back)",
                            t0.elapsed().as_millis()
                        );
                        demote(&mut order, &mut head);
                    }
                    Ok(Ok(h)) => {
                        if base_height == 0 && h.hash() != self.genesis {
                            return Err(SyncError::FetchBlock {
                                hash: format!("{}", self.genesis),
                                reason: "returned header is not the genesis header".to_string(),
                            });
                        }
                        if base_height > 0
                            && cp_row_hash(&cps, base_height).is_some_and(|cp_h| cp_h != h.hash())
                        {
                            return Err(SyncError::FetchBlock {
                                hash: format!("{base_hash}"),
                                reason: "returned header does not match the checkpoint row"
                                    .to_string(),
                            });
                        }
                        eprintln!(
                            "batch: {ep} headers=1 bytes=80 ms={}",
                            t0.elapsed().as_millis()
                        );
                        got = Some(h);
                    }
                    Ok(Err(e)) => {
                        eprintln!(
                            "batch: {ep} headers=1 bytes=0 ms={} (base-header fetch failed: \
                             {e} — next peer)",
                            t0.elapsed().as_millis()
                        );
                        last_err = Some(e);
                        rotate(&mut head, order.len());
                    }
                }
                if attempts > order.len() as u32 * 2 {
                    break;
                }
            }
            let base_hdr = got.ok_or_else(|| {
                last_err.unwrap_or(SyncError::FetchBlock {
                    hash: format!("{base_hash}"),
                    reason: "no peer served the base header".to_string(),
                })
            })?;
            store
                .append(&base_hdr)
                .map_err(|e| SyncError::Store(e.to_string()))?;
            local = base_height;
        }

        // ---- 3. first agreement pass (target + ctx tip height) ---------
        let decision0 = self.agreement.decide(tips, local);
        let mut target = decision0.target.max(local);
        progress.set_target(target);
        // P4F-10 (Fable F015): a lone outlier above the quorum target is
        // demoted for the run — it leads the rotation no further (it cannot
        // serve headers above the quorum, so it would only burn stalls).
        if !decision0.demoted.is_empty() {
            eprintln!(
                "sync: demoting {} peer(s) announcing above the quorum target {target} \
                 (lone outlier — inflated starting_height suspected)",
                decision0.demoted.len()
            );
            demote_tipped(&mut order, &mut head, &decision0.demoted);
        }
        let ctx_tip = Self::net_tip(&decision0, tips, local);

        // Difficulty window: the up-to-61 stored headers ending at the local
        // tip. Heights at or above the run base must exist (hard error).
        // Below the base a missing record simply ends the walk: the consumer
        // may have pre-seeded the 60 pre-headers preceding the checkpoint
        // into the dat (PLAN §5.4 — `sync_probe` seeds them from the
        // committed mainnet table when the dat's base is 60 below the run
        // base), and then the window is full 61 on a mainnet cold start.
        // With nothing stored before the base the window degenerates to
        // [base..=local] and A3 fails closed to powLimit on the incomplete
        // window (its documented contract — docs/spec/ERRATA.md;
        // regtest/fixture chains sit inside the min-difficulty range and
        // are unaffected).
        let mut window: Vec<HeaderMeta> = Vec::with_capacity(61);
        let wlo = local.saturating_sub(60);
        for h in (wlo..=local).rev() {
            match store.read_header(h) {
                Some(hdr) => window.push(HeaderMeta {
                    height: h,
                    time: hdr.time,
                    bits: hdr.bits,
                }),
                None if h >= base_height => {
                    return Err(SyncError::Store(format!("missing header at {h}")));
                }
                None => break, // nothing stored before the run base
            }
        }
        window.reverse();

        // ---- 4. segmented download --------------------------------------
        let mut served: BTreeSet<String> = BTreeSet::new();
        // Audit batch ids are unique per **pool**, not per run: the pool
        // outlives `run_inner` (the driver's policy persists across
        // passes), so restarting at 0 would make this pass's first batch
        // collide with settled ids and be silently dropped by the pool's
        // idempotent re-enqueue guard (P2-A4-F).
        let mut audit_seq = self.policy.next_audit_id();
        // Audit-class headers enqueued this run (drain deadline + the
        // run's audit summary; P3-H2).
        let mut audit_queued = 0u64;
        // P4-G-F3 decision 2: the pool gets no audit items until the tip
        // window has passed its synchronous gate. Everything queued during
        // the run (the stale-audit requeue below + each batch's Audit class)
        // sits here and is released once, after the download — the pool
        // stays idle during the run, so it no longer slows the synchronous
        // tip-window gate (ADR-0002).
        let mut deferred: Vec<AuditItem> = Vec::new();
        // ---- 3b. stale-audit requeue (P3-H3, Fable F15 part 2; P4F-18,
        // P4F-19) ---
        // A previous run's drain may have left Audit-class headers
        // unfinished: its persisted mark (meta `pow_audited_through`) sits
        // below the lowest of them. Re-audit every stored header above the
        // mark, up to the store tip from before this run's download, that
        // the pool does not already hold (P3-H3-F1) or hold a settled
        // verdict for (same bytes, not yet collected: P6-X66) — at or below
        // the store
        // base nothing is stored, and at or below the newest checkpoint the
        // coverage is the checkpoint table's job (never unverified).
        // P4F-19 widened this from `local.min(window_hi)`: a run under a
        // higher target stored headers above THIS run's window that cleared
        // no gate of this run (and, Audit-class there, cleared none at
        // all), and that run's pool is gone — a one-shot sync exits with it
        // — so step 7 may not count them (a height counts only when this
        // run verified it); the gap is re-audited instead. The cost of the
        // widening is at most one tip window on a run that starts with an
        // unfinished gap (decision 3); a caught-up run (mark at the tip)
        // still requeues nothing, and what the pool still holds is skipped
        // below — a shared pool never requeues a live header (the P4F-18
        // gain). The drain below settles what is queued (or times out,
        // leaving the mark put); a failure among them rolls back exactly
        // like the drain's (below).
        let old_mark = get_meta(store.db(), "pow_audited_through")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        let lo = old_mark
            .max(self.params.newest_checkpoint_height)
            .max(store.dat.base_height());
        // This run's tip-window bound: `classify` gates a header
        // synchronously (never audits it) when `height > ctx_tip −
        // tip_window`. Step 7 counts a stored height as verified only when
        // THIS run gated it at storage (P4F-19) — see there. `ctx_tip` is
        // fixed for the run, so the bound cannot move within it.
        let window_hi = ctx_tip.saturating_sub(self.params.tip_window);
        // Every stored height above the mark (up to the pre-download tip)
        // can still need a background audit — including heights above
        // `window_hi` that a previous run under a higher target stored
        // (P4F-19).
        let upper = local;
        if lo < upper {
            // P3-H3-R note 2 (P3-H3-F1): a previous pass's timed-out drain
            // may have left headers still settling in the pool. The pool
            // dedups by batch id only, so fresh ids for the same heights
            // would audit them twice and stretch this pass's drain deadline
            // (50 ms per queued header). Skip what the pool still holds;
            // count only the new items toward the deadline.
            let live: BTreeSet<u64> = self.policy.live_heights().into_iter().collect();
            // P6-X66 (P6-G report D3): skip what has already SETTLED but is
            // not collected yet, too. A long startup leaves its backlog
            // hashing past the drain cap; on a shared pool (LiveNet's steady
            // rounds) the next pass finds much of it settled and waiting for
            // the drain, and requeuing it audited ~50k mainnet headers twice
            // (a 1-2 min CPU burst). A header is skipped only when a settled
            // verdict exists for its exact stored bytes (height, 80-byte
            // preimage, bits): the same input gives the same verdict. The
            // lookup is read-only, so the drain below still collects that
            // verdict: a pass feeds step 7's mark, a failure bans and rolls
            // back, exactly as before (and a run that errors first leaves it
            // in the pool for the next pass). Taken after the live snapshot
            // on purpose: a batch leaves `live` and joins the settled list
            // under one pool lock, so a batch that settles in between is in
            // this lookup. The guarantee is unchanged: every stored header
            // above the mark gets one settled audit before the mark passes
            // it.
            let settled = self.policy.settled_items(lo + 1, upper);
            let mut requeue: Vec<AuditItem> = Vec::new();
            let mut skipped_live = 0usize;
            let mut skipped_settled = 0usize;
            for h in (lo + 1)..=upper {
                if live.contains(&h) {
                    skipped_live += 1;
                    continue; // still settling in the pool from an earlier pass
                }
                let hdr = store
                    .read_header(h)
                    .ok_or_else(|| SyncError::Store(format!("missing header at {h}")))?;
                let bytes = header_bytes(&hdr).map_err(|e| SyncError::Gate {
                    height: h,
                    reason: e.to_string(),
                })?;
                if settled.contains(&(h, bytes, hdr.bits)) {
                    skipped_settled += 1;
                    continue; // settled, waiting for the drain's collect (P6-X66)
                }
                requeue.push(AuditItem {
                    height: h,
                    header: bytes,
                    bits: hdr.bits,
                    // No peer served this header (it came from the store):
                    // on a PoW failure the ban hook's endpoint parse skips
                    // it — there is nothing to ban.
                    peer: "store".to_string(),
                });
            }
            if !requeue.is_empty() {
                // P4-G-F3 decision 2: queued now, released only after the
                // tip window passes its synchronous gate (step 4b below).
                let n = requeue.len();
                audit_queued += n as u64;
                deferred.extend(requeue);
                eprintln!(
                    "sync: requeuing {n} stored header(s) above the audited mark \
                     ({old_mark}) up to the pre-download tip (≤ {upper}) for background PoW \
                     ({skipped_live} still live in the pool, {skipped_settled} already \
                     settled; skipped)"
                );
            }
        }
        // P4F-19: the store tip before this run's download. Step 7's window
        // clause counts a stored height as verified only when THIS run
        // stored it (heights above this bound, gated synchronously at
        // storage); a previous run's window is never trusted as-is.
        let local_before_download = local;
        if local < target {
            progress.transition_to(SyncPhase::HeaderSync);
            // P6-F014a: the segments go across the handshaken peers — up
            // to LANE_CAP lanes fetch them at once; they verify and append
            // in order, so the difficulty window advances exactly as the
            // old serial pass did. `order`/`head` stay untouched: each
            // lane keeps its own copy of the order (per-lane demotion),
            // and step 6's extra fetches walk the original order.
            let (new_local, _downloaded) = self
                .download_segments(
                    store,
                    &order,
                    &cps,
                    local,
                    &mut target,
                    &mut window,
                    ctx_tip,
                    &mut progress,
                    &mut deferred,
                    &mut audit_queued,
                    &mut served,
                    *deadline,
                )
                .await?;
            local = new_local;
        }

        // ---- 4b. release the background audits (P4-G-F3 decision 2) ---
        // The pool got nothing during the run: the tip window has now
        // passed its synchronous gate (the download is done — or there was
        // nothing to download), so everything queued this run is released
        // at once. Audits only gate Final, not "synced" (PLAN §5.5 row 3),
        // so seconds of delay don't matter — and the idle pool during the
        // run never contends with the gate: this release-after-gate timing
        // is what keeps it off the sync path (the F3 8-thread cap is
        // withdrawn, P4-G-F5 / ADR-0002).
        for chunk in deferred.chunks(64) {
            let _ = self.policy.audit(audit_seq, chunk.to_vec());
            audit_seq += 1;
        }

        // ---- 5. audit drain --------------------------------------------
        progress.transition_to(SyncPhase::AuditDrain);
        // P4F-18: production waits a **bounded** time here (P4-G-F2 made
        // it zero). The pool keeps hashing after the run returns only
        // while this process lives — a one-shot `rl-cli sync` exits with
        // its unsettled audits, so the persisted mark never advanced
        // across runs (P4F-T1: at chain 872, 24 syncs, mark stuck at 0,
        // rows Confirmed forever in mainnet mode). The bounded cap lets
        // the backlog settle within the run, and later runs requeue any
        // residue (step 3b) and ratchet `pow_audited_through` forward
        // (decision 1) — while keeping one-shot syncs under mainnet-ro's
        // 15 s target (see `AUDIT_DRAIN_CAP`). "synced" still blocks on
        // the tip window only (PLAN §5.5 row 3, ADR-0002): the wait is
        // after the gate and after `decision0`; it delays the run's
        // return, never its verdict. In a long-lived caller (`LiveNet`
        // steady rounds, `sync_probe` passes) the pool keeps hashing
        // between runs as before; every later run collects what settled
        // and rolls back + bans on a failure (A5-1-ER F3, P3-H2).
        // `with_drain_floor` is the test seam: a set floor overrides the
        // cap (a test's drain waits exactly its floor for its pool to
        // settle).
        let drain_started = Instant::now();
        let drain_budget = match self.drain_floor {
            Some(floor) => floor,
            None => match deadline {
                Some(d) => d
                    .saturating_duration_since(Instant::now())
                    .min(AUDIT_DRAIN_CAP),
                None => AUDIT_DRAIN_CAP,
            },
        };
        self.policy.wait_idle(Some(drain_budget));
        let mut audit_failures = 0u64;
        let mut audit_passed = 0u64;
        let mut lowest_failed: Option<u64> = None;
        // P4F-18: heights whose background audit settled with a pass this
        // run — step 7 extends the verified prefix over them (the mark
        // ratchet). Outcomes carry their own heights (P4F-18), so a
        // previous pass's batch settling in this one counts too: every
        // settled height above the persisted mark is either counted here
        // or requeued by step 3b — nothing verified is lost.
        let mut settled_passed: BTreeSet<u64> = BTreeSet::new();
        for outcome in self.policy.collect() {
            // The policy's ban hook has already fired per failed header (the
            // serving peer is out of the next pass' pool). A failed header is
            // Audit class — below the tip window — so it cleared the
            // synchronous gate and is already stored: counting it here would
            // leave the bad-PoW prefix in `headers.dat`, and the next run
            // would resume from the stored tip (the ban stops the peer, not
            // the data — A5-1-ER F3).
            audit_passed += outcome.passed as u64;
            settled_passed.extend(outcome.passed_heights);
            for f in &outcome.failures {
                audit_failures += 1;
                lowest_failed = Some(lowest_failed.map_or(f.height, |m| m.min(f.height)));
            }
        }
        let unfinished = self.policy.pending_items() as u64;
        let lowest_unfinished = self.policy.lowest_pending_height();
        eprintln!(
            "audit: {audit_queued} queued, {audit_passed} passed, {audit_failures} failed, \
             {unfinished} unfinished in {:.1} s",
            drain_started.elapsed().as_secs_f64()
        );
        let audit_summary = AuditSummary {
            queued: audit_queued,
            passed: audit_passed,
            failed: audit_failures,
            unfinished,
            lowest_unfinished,
        };
        if let Some(low) = lowest_failed {
            // Drop the branch: roll the store back below the lowest failed
            // height (the base record is never dropped), so the failed
            // height becomes unreadable. The pass then ends not-synced
            // (`local` now sits below the agreed target), and the next pass
            // refetches the range from a peer that was not banned — the
            // production loop resumes every pass from the stored tip.
            let new_tip = store
                .truncate_below(low)
                .unwrap_or_else(|| store.dat.base_height());
            local = new_tip;
            eprintln!(
                "sync: {audit_failures} header(s) failed background PoW audit (serving peers banned); \
                 dropped the branch below height {low} (tip now {new_tip}) — the next pass \
                 refetches from a different peer"
            );
        }

        // ---- 6. re-decide + disagreement extras --------------------------
        let decision = self.agreement.decide(tips, local);
        for w in &decision.warnings {
            eprintln!("sync: warning: {w}");
        }
        // P4F-10: re-apply the demotion at the run's end (the extra fetches
        // below walk `order` — an outlier that announced above the re-decided
        // target stays at the back for them too).
        if !decision.demoted.is_empty() {
            demote_tipped(&mut order, &mut head, &decision.demoted);
        }
        if decision.extra_fetch_peers > 0 {
            // §5.13: fetch headers from 2 more peers (unused ones first),
            // in the run's order (fastest handshake first — P4-G-F3
            // decision 1; `order` is `peers` with timed-out peers moved to
            // the back).
            let mut extras: Vec<&Endpoint> = order
                .iter()
                .filter(|p| !served.contains(&ep_str(p)))
                .take(2)
                .collect();
            if extras.len() < 2 {
                extras = order.iter().take(2).collect();
            }
            for ep in extras {
                let cursor = Self::tip_hash(store, local)?;
                let batch = match self
                    .fetcher
                    .fetch_headers(ep, cursor, local + 1, MAX_HEADERS_RESULTS, BlockHash::ZERO)
                    .await
                {
                    Ok(b) => b,
                    Err(_) => continue, // best effort
                };
                if batch.is_empty() {
                    continue;
                }
                let mut audit_queue: Vec<AuditItem> = Vec::new();
                if self
                    .validate_batch(
                        &batch,
                        local,
                        &BatchContext {
                            cursor,
                            end_hash: BlockHash::ZERO,
                            completes: false,
                            tip_height: ctx_tip,
                        },
                        &ep_str(ep),
                        &mut window,
                        &mut audit_queue,
                    )
                    .is_ok()
                {
                    // Extra audits are queued for the next drain: the pool
                    // outlives this run (the policy persists across passes),
                    // so their results settle there (P3-H2 — `AuditSummary`
                    // documents the split).
                    for chunk in audit_queue.chunks(64) {
                        let _ = self.policy.audit(audit_seq, chunk.to_vec());
                        audit_seq += 1;
                    }
                    for h in &batch {
                        store
                            .append(h)
                            .map_err(|e| SyncError::Store(e.to_string()))?;
                    }
                    local += batch.len() as u64;
                    progress.advance(local);
                }
            }
        }

        // ---- 7. finish ----------------------------------------------------
        // Honest `pow_verified_through` (P3-H3, Fable F15 part 2; P4F-18
        // ratchet; P4F-19 window trust): the highest stored height whose
        // whole prefix is PoW-verified. A stored height above the old mark
        // counts once a run's gate verified it: either a background audit
        // that settled (step 3b requeues every stored height above the mark
        // up to this run's pre-download tip, so heights a previous run left
        // unsettled re-audit here), or the synchronous tip-window gate that
        // ran when THIS run stored it (heights above
        // `local_before_download` and above `window_hi` — it downloads only
        // those, and it gates them synchronously, never audited). A prior
        // run's window is never counted as-is (P4F-19): its target — and
        // hence its `window_hi` — may have been higher than this run's, so
        // a header inside it can sit outside this run's window having
        // cleared no gate of this run (and, Audit-class there, none at
        // all) — its pool is gone with the process, so only a settled
        // audit verifies it. Headers at or below the newest checkpoint
        // count as verified. The mark **ratchets** — it starts at the
        // persisted mark (everything ≤ it is verified by invariant) and
        // extends over this run's settled audits and its own download. It
        // never passes an unfinished or failed audit: a failure already
        // rolled the store back below it (so the scan is bounded by the new
        // tip), and any height still live in the pool stops the scan — the
        // next run requeues the gap (step 3b) and the mark catches up.
        // Persisted in the store's meta so it survives the process
        // (`tip_from` reports it to the ledger).
        let live_now: BTreeSet<u64> = self.policy.live_heights().into_iter().collect();
        let mut mark = old_mark
            .max(self.params.newest_checkpoint_height)
            .max(store.dat.base_height())
            .min(local);
        while mark < local {
            let k = mark + 1;
            let verified = settled_passed.contains(&k)
                || (k > local_before_download && k > window_hi && !live_now.contains(&k));
            if !verified {
                break; // unfinished audit (or a reorg gap) below the window
            }
            mark = k;
        }
        set_meta(store.db(), "pow_audited_through", &mark.to_string())
            .map_err(|e| SyncError::Store(e.to_string()))?;
        if mark < local {
            eprintln!(
                "sync: pow verified through {mark} of tip {local} — the next run \
                 re-audits the gap"
            );
        }
        if decision.synced && local >= target {
            progress.transition_to(SyncPhase::Synced);
            progress.update_eta(0.0);
        }

        Ok(SyncReport {
            progress,
            decision,
            bans: std::mem::take(&mut self.bans),
            audit: audit_summary,
            pow_audited_through: mark,
            duration: started.elapsed(),
        })
    }

    /// P6-F014a: one parallel header lane as a boxed future. The lane
    /// serves its assigned segments from its own peer — the run's order
    /// (fastest handshake first) with the lane's slot as starting point,
    /// or the coordinator's chosen re-fetch peer after a failed batch.
    /// Per batch: a timeout demotes the peer within this lane, an empty
    /// reply or fetch error rotates to the next peer (the segment's
    /// remainder moves to another peer), and a full rotation of empty
    /// replies at a cursor lowers the shared target to the network tip
    /// (P4F-10 decision 2, generalized: the effective tip may sit above
    /// the pre-download local tip).
    #[allow(clippy::too_many_arguments)]
    fn make_lane<'a>(
        this: &'a Self,
        order: &'a [Endpoint],
        segs: &'a [Segment],
        seg_locators: &'a [BlockHash],
        assignments: &'a [(usize, Option<usize>)],
        stalls: &'a AtomicU32,
        stall_cap: u32,
        empty_peers: &'a Mutex<BTreeSet<String>>,
        abort: &'a AtomicBool,
        target: &'a Mutex<u64>,
        deadline: Option<Instant>,
        target_expected: &'a str,
    ) -> Pin<Box<dyn Future<Output = LaneReport> + Send + 'a>> {
        Box::pin(async move {
            let mut report = LaneReport::default();
            // Per-lane serve order: a copy of the run's order; the lane
            // demotes/rotates within its own copy (a slow peer drops out
            // of this lane; a globally slow peer drops out of every lane
            // that meets it).
            let mut local_order: Vec<Endpoint> = order.to_vec();
            let mut head: usize;
            for &(seg_idx, from_peer) in assignments {
                if abort.load(Ordering::Relaxed) || report.fail.is_some() {
                    break;
                }
                let seg = &segs[seg_idx];
                let tgt0 = *target.lock().unwrap_or_else(PoisonError::into_inner);
                if seg.start > tgt0 {
                    break; // the target lowered below this segment
                }
                head = from_peer.unwrap_or(seg_idx % local_order.len());
                let mut locator = seg_locators[seg_idx];
                let mut cursor = seg.start;
                let mut seg_batches: Vec<(Endpoint, Vec<BlockHeader>)> = Vec::new();
                loop {
                    let tgt = *target.lock().unwrap_or_else(PoisonError::into_inner);
                    if abort.load(Ordering::Relaxed) || cursor > seg.end || cursor > tgt {
                        break;
                    }
                    if this.check_deadline(deadline).is_err() {
                        report.fail = Some(SyncError::Deadline);
                        break;
                    }
                    let ep = local_order[head].clone();
                    let max = ((seg.end.min(tgt) - cursor + 1) as usize).min(MAX_HEADERS_RESULTS);
                    let t0 = Instant::now();
                    match tokio::time::timeout(
                        BATCH_FETCH_TIMEOUT,
                        this.fetcher
                            .fetch_headers(&ep, locator, cursor, max, seg.end_hash),
                    )
                    .await
                    {
                        Err(_) => {
                            eprintln!(
                                "batch: {ep} headers=0 bytes=0 ms={} (timed out — \
                                 {ep} moved to the back of this lane)",
                                t0.elapsed().as_millis()
                            );
                            demote(&mut local_order, &mut head);
                            if stalls.fetch_add(1, Ordering::SeqCst) + 1 >= stall_cap {
                                report.fail = Some(SyncError::NoSegment {
                                    expected: target_expected.to_string(),
                                });
                            }
                        }
                        Ok(Ok(batch)) if batch.is_empty() => {
                            eprintln!(
                                "batch: {ep} headers=0 bytes=0 ms={} (empty — peer behind \
                                 the cursor; next peer)",
                                t0.elapsed().as_millis()
                            );
                            rotate(&mut head, local_order.len());
                            if stalls.fetch_add(1, Ordering::SeqCst) + 1 >= stall_cap {
                                report.fail = Some(SyncError::NoSegment {
                                    expected: target_expected.to_string(),
                                });
                            }
                            // A full rotation of empty replies at the same
                            // cursor (no batch served in between) means
                            // the network is AT the tip: every peer has
                            // nothing beyond it, so lower the target (the
                            // serial pass lowered it to the local tip;
                            // here the cursor may already be past it).
                            let full_rotation = {
                                let mut set =
                                    empty_peers.lock().unwrap_or_else(PoisonError::into_inner);
                                set.insert(ep_str(&ep)) && set.len() == local_order.len()
                            };
                            if full_rotation {
                                eprintln!(
                                    "sync: full rotation of empty replies at height {cursor} \
                                     — every peer is at its tip; lowering the target to the \
                                     network tip"
                                );
                                let lowered = cursor.saturating_sub(1);
                                let mut t = target.lock().unwrap_or_else(PoisonError::into_inner);
                                *t = (*t).min(lowered);
                                report.empty_cursor = Some(cursor);
                                abort.store(true, Ordering::Relaxed);
                            }
                        }
                        Ok(Err(e)) => {
                            eprintln!(
                                "batch: {ep} headers=0 bytes=0 ms={} (fetch failed: {e} — \
                                 next peer)",
                                t0.elapsed().as_millis()
                            );
                            rotate(&mut head, local_order.len());
                            if stalls.fetch_add(1, Ordering::SeqCst) + 1 >= stall_cap {
                                report.fail = Some(e);
                            }
                        }
                        Ok(Ok(mut batch)) => {
                            // A peer may overshoot the segment boundary
                            // (or the lowered target): drop the excess so
                            // the end-hash check still applies.
                            let take = batch.len().min((seg.end.min(tgt) - cursor + 1) as usize);
                            batch.truncate(take);
                            if batch.is_empty() {
                                break; // the target moved below the cursor
                            }
                            eprintln!(
                                "batch: {ep} headers={} bytes={} ms={}",
                                batch.len(),
                                batch.len() * 80,
                                t0.elapsed().as_millis()
                            );
                            // A served batch resets the shared stall count
                            // and the at-tip rotation (the cursor moved).
                            stalls.store(0, Ordering::SeqCst);
                            empty_peers
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .clear();
                            locator = batch.last().map(|h| h.hash()).unwrap_or(locator);
                            seg_batches.push((ep.clone(), batch));
                            cursor += seg_batches.last().map(|(_, b)| b.len() as u64).unwrap_or(0);
                        }
                    }
                }
                for (peer, batch) in seg_batches {
                    report.served.push((seg_idx, peer, batch));
                }
            }
            report
        })
    }

    /// P6-F014a: the segmented download across the handshaken peers.
    ///
    /// Segments (checkpoint-anchored, see [`Segment`]) are split over up
    /// to [`LANE_CAP`] parallel lanes — one per peer (the run's order,
    /// fastest handshake first), round-robin over the segment indices.
    /// Phase A fetches all pending segments at once (each lane serves its
    /// segments from its own peer; a slow or failed lane's segment moves
    /// to another peer); phase B then verifies the buffered segments in
    /// segment order and appends them to the store — the difficulty
    /// `window` advances exactly as the old serial pass did (linkage
    /// against the previous segment's tail, the A4 gate per batch, the
    /// end-hash check at every checkpoint). A segment whose batch fails
    /// verification is banned (its serving peer) and refetched whole from
    /// the next non-banned peer (P4-G-F3 decision 1, multi-peer form);
    /// the stall cap and the full-rotation-of-empty target lowering are
    /// the serial pass's (P4F-10 decision 2, generalized).
    ///
    /// Returns `(new local tip, header count downloaded)`.
    #[allow(clippy::too_many_arguments)]
    async fn download_segments(
        &mut self,
        store: &mut Store,
        order: &[Endpoint],
        cps: &[Checkpoint],
        start_local: u64,
        target: &mut u64,
        window: &mut Vec<HeaderMeta>,
        ctx_tip: u64,
        progress: &mut SyncProgress,
        deferred: &mut Vec<AuditItem>,
        audit_queued: &mut u64,
        served: &mut BTreeSet<String>,
        deadline: Option<Instant>,
    ) -> Result<(u64, u64), SyncError> {
        let stall_cap = order.len() as u32 * 2;
        let target_expected = format!("{target}");

        // Segments at the checkpoint boundaries (the serial pass computed
        // the same boundary per batch; here they are all at once).
        let mut segs: Vec<Segment> = Vec::new();
        {
            let mut cur = start_local;
            for cp in cps
                .iter()
                .filter(|c| c.height > start_local && c.height <= *target)
            {
                segs.push(Segment {
                    start: cur + 1,
                    end: cp.height,
                    end_hash: cp.hash,
                });
                cur = cp.height;
            }
            if cur < *target {
                segs.push(Segment {
                    start: cur + 1,
                    end: *target,
                    end_hash: BlockHash::ZERO,
                });
            }
        }
        if segs.is_empty() {
            return Ok((start_local, 0));
        }

        // The parent hash each segment's first header links to: the
        // pre-download store tip for the first segment, the checkpoint
        // row for the rest (always known — nothing is fetched for it).
        let mut seg_locators: Vec<BlockHash> = Vec::with_capacity(segs.len());
        for seg in &segs {
            seg_locators.push(if seg.start - 1 == start_local {
                Self::tip_hash(store, start_local)?
            } else {
                cp_row_hash(cps, seg.start - 1).ok_or_else(|| {
                    SyncError::Store(format!(
                        "no checkpoint row at {} (segment {}..{})",
                        seg.start - 1,
                        seg.start,
                        seg.end
                    ))
                })?
            });
        }

        let n = segs.len();
        let lane_count = order.len().min(LANE_CAP);
        let mut states: Vec<SegState> = vec![SegState::Pending; n];
        let mut refetch_from: Vec<Option<usize>> = vec![None; n];
        // P6-F014a-F1: verification failures per segment. A served batch
        // (for ANY segment) must not reset this bound — it is incremented
        // only by the segment's own failed batches, so `stall_cap` failures
        // on one segment reach the error even while other lanes keep
        // fetching (the shared lane counter below still bounds the
        // no-one-serves-anything case).
        let mut seg_fail: Vec<u32> = vec![0; n];
        let stalls = Arc::new(AtomicU32::new(0));
        let empty_peers = Arc::new(Mutex::new(BTreeSet::new()));
        let abort = Arc::new(AtomicBool::new(false));
        let shared_target = Arc::new(Mutex::new(*target));
        // Peers banned by an earlier pass (this run adds to `banned` as
        // batches fail — a re-fetch never goes to a banned peer).
        let mut banned: BTreeSet<String> = self
            .bans
            .entries()
            .iter()
            .map(|b| ep_str(&b.endpoint))
            .collect();
        let mut local = start_local;
        let mut downloaded = 0u64;
        let dl_started = Instant::now();

        loop {
            self.check_deadline(deadline)?;

            // ---- phase A: fetch the pending segments, lanes in parallel --
            let tgt = *shared_target.lock().unwrap_or_else(PoisonError::into_inner);
            let pending: Vec<usize> = (0..n)
                .filter(|&i| matches!(states[i], SegState::Pending))
                .filter(|&i| segs[i].start <= tgt)
                .collect();
            if pending.is_empty() {
                break;
            }
            // Round-robin over the lanes; a re-fetch keeps the coordinator's
            // chosen starting peer (the next non-banned after the failing
            // one — P4-G-F3 decision 1, multi-peer form).
            let mut lanes: Vec<Vec<(usize, Option<usize>)>> = vec![Vec::new(); lane_count];
            for &i in &pending {
                lanes[i % lane_count].push((i, refetch_from[i]));
            }
            let mut futs: Vec<Pin<Box<dyn Future<Output = LaneReport> + Send>>> =
                Vec::with_capacity(lanes.len());
            for (_, assignments) in lanes.iter().enumerate().filter(|(_, a)| !a.is_empty()) {
                futs.push(Self::make_lane(
                    self,
                    order,
                    &segs,
                    &seg_locators,
                    assignments,
                    &stalls,
                    stall_cap,
                    &empty_peers,
                    &abort,
                    &shared_target,
                    deadline,
                    &target_expected,
                ));
            }
            let mut fetched_any = false;
            for rep in LaneJoin::new(futs).await {
                if let Some(c) = rep.empty_cursor {
                    *target = (*target).min(c.saturating_sub(1));
                    progress.set_target(*target);
                }
                if let Some(e) = rep.fail {
                    return Err(e);
                }
                for (_seg_idx, peer, _batch) in &rep.served {
                    served.insert(ep_str(peer));
                }
                let mut by_seg: BTreeMap<usize, Vec<(Endpoint, Vec<BlockHeader>)>> =
                    BTreeMap::new();
                for (seg_idx, peer, batch) in rep.served {
                    by_seg.entry(seg_idx).or_default().push((peer, batch));
                }
                if !by_seg.is_empty() {
                    fetched_any = true;
                }
                for (seg_idx, batches) in by_seg {
                    states[seg_idx] = SegState::Downloaded(batches);
                }
            }

            // ---- phase B: verify + append, in segment order --------------
            let mut appended_any = false;
            for i in 0..n {
                match &states[i] {
                    SegState::Done => {}
                    SegState::Pending => {
                        break; // later segments wait on this one's window
                    }
                    SegState::Downloaded(batches) => {
                        let tgt = *shared_target.lock().unwrap_or_else(PoisonError::into_inner);
                        if segs[i].start > tgt {
                            // The target lowered below this segment: drop
                            // it (nothing past the network tip exists).
                            states[i] = SegState::Done;
                            continue;
                        }
                        // P6-F014a-F1: rollback snapshot — when a batch of
                        // this segment fails, the segment's stored part
                        // comes back out of the store, and these three
                        // revert to exactly this point (no header of a
                        // failed segment survives in the store, the audit
                        // queue or the difficulty window).
                        let deferred_len = deferred.len();
                        let audit_queued_before = *audit_queued;
                        let window_len = window.len();
                        let mut ok = true;
                        let mut batch_base = segs[i].start;
                        let mut cursor_hash = seg_locators[i];
                        for (peer, batch) in batches {
                            // A lane may have fetched ahead of a target
                            // lowered by another lane: append only what
                            // sits at or below the lowered target.
                            let take = batch.len().min((tgt - batch_base + 1) as usize);
                            if take == 0 {
                                break; // the target moved into/below this batch
                            }
                            let batch = &batch[..take];
                            let vctx = BatchContext {
                                cursor: cursor_hash,
                                end_hash: segs[i].end_hash,
                                completes: local + batch.len() as u64 == segs[i].end
                                    && segs[i].end_hash != BlockHash::ZERO,
                                tip_height: ctx_tip,
                            };
                            let mut audit_queue: Vec<AuditItem> = Vec::new();
                            match self.validate_batch(
                                batch,
                                batch_base - 1,
                                &vctx,
                                &ep_str(peer),
                                window,
                                &mut audit_queue,
                            ) {
                                Ok(()) => {
                                    // Enqueue post-checkpoint audits,
                                    // append, advance. A verified batch
                                    // resets the stall count and the
                                    // at-tip rotation (same as the serial
                                    // pass).
                                    stalls.store(0, Ordering::SeqCst);
                                    empty_peers
                                        .lock()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .clear();
                                    *audit_queued += audit_queue.len() as u64;
                                    deferred.extend(audit_queue);
                                    for h in batch {
                                        store
                                            .append(h)
                                            .map_err(|e| SyncError::Store(e.to_string()))?;
                                    }
                                    cursor_hash =
                                        batch.last().map(|h| h.hash()).unwrap_or(cursor_hash);
                                    batch_base += batch.len() as u64;
                                    local += batch.len() as u64;
                                    downloaded += batch.len() as u64;
                                    appended_any = true;
                                    progress.advance(local);
                                    let secs = dl_started.elapsed().as_secs_f64().max(1e-6);
                                    let rate = downloaded as f64 / secs;
                                    if rate > 0.0 {
                                        progress.update_eta(rate);
                                    }
                                }
                                Err(e) => {
                                    // Corrupt/gated batch: ban the serving
                                    // peer and refetch the whole segment
                                    // from a different one.
                                    // P6-F010-F1: time-too-new is Core's
                                    // `state.Invalid(false)` (DoS 0) — a
                                    // clock mismatch, not bad peer data;
                                    // the peer stays usable (no ban).
                                    let time_too_new = matches!(
                                        &e,
                                        SyncError::Gate { reason: r, .. }
                                            if r.contains("time-too-new")
                                    );
                                    if !time_too_new {
                                        let reason = if matches!(&e, SyncError::Gate { reason: r, .. } if r.contains("PoW"))
                                        {
                                            BadData::InvalidPowTipWindow
                                        } else {
                                            BadData::MalformedMessage
                                        };
                                        self.bans.add(PendingBan {
                                            endpoint: peer.clone(),
                                            reason,
                                        });
                                        banned.insert(ep_str(peer));
                                    }
                                    // P6-F014a-F1: earlier batches of this
                                    // segment may already be in the store
                                    // (a bad batch landing mid-segment is
                                    // the routine case — the widest
                                    // mainnet gap holds ~479 batches).
                                    // Roll the stored part back below the
                                    // segment start before the refetch:
                                    // the re-append would otherwise write
                                    // the fresh headers at the old tip,
                                    // break the link, and ban the clean
                                    // peer for it. `local`, the queued
                                    // audit items and the difficulty
                                    // window revert with the store (the
                                    // monotonic progress keeps its
                                    // high-water mark by design — the
                                    // refetch lands it at the true tip).
                                    let new_tip = store
                                        .truncate_below(segs[i].start)
                                        .unwrap_or_else(|| store.dat.base_height());
                                    local = new_tip;
                                    deferred.truncate(deferred_len);
                                    *audit_queued = audit_queued_before;
                                    window.truncate(window_len);
                                    // The run always ends: the failure is
                                    // counted per segment and is never
                                    // reset by a batch served for another
                                    // segment, so `stall_cap` failures on
                                    // one segment reach the error even
                                    // while other lanes keep fetching.
                                    // (A ban failure ends sooner: each one
                                    // bans a new peer, and the exhaustion
                                    // below fails the run when no
                                    // non-banned peer is left.)
                                    seg_fail[i] += 1;
                                    if seg_fail[i] >= stall_cap {
                                        return Err(e);
                                    }
                                    // The bad batch's peer serves no
                                    // further batches this run: refetch
                                    // the segment from the next non-banned
                                    // peer in the run order (P4-G-F3
                                    // decision 1) — never a banned peer.
                                    let pos = order
                                        .iter()
                                        .position(|o| ep_str(o) == ep_str(peer))
                                        .unwrap_or(0);
                                    let mut j = (pos + 1) % order.len();
                                    let mut spins = 0;
                                    while banned.contains(&ep_str(&order[j])) && spins < order.len()
                                    {
                                        j = (j + 1) % order.len();
                                        spins += 1;
                                    }
                                    if spins == order.len() {
                                        // Every peer is banned: no
                                        // non-banned peer can produce this
                                        // segment — end the run in this
                                        // pass with the existing no-segment
                                        // error (never spin).
                                        return Err(SyncError::NoSegment {
                                            expected: target_expected.to_string(),
                                        });
                                    }
                                    refetch_from[i] = Some(j);
                                    states[i] = SegState::Pending;
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        if ok {
                            states[i] = SegState::Done;
                        } else {
                            // A segment failed verification: later segments
                            // wait on its tail — stop this pass's phase B
                            // (the outer loop refetches the failed segment
                            // and restarts phase B from the front).
                            break;
                        }
                    }
                }
            }
            if !fetched_any && !appended_any {
                // Nothing fetched, nothing appended: no peer can advance
                // any segment. (Bounded — the lanes' stall caps already
                // fail most of these.)
                return Err(SyncError::NoSegment {
                    expected: target_expected,
                });
            }
        }
        Ok((local, downloaded))
    }
}

/// The hash recorded in the checkpoint row at `height` (for cold-start
/// cross-checks).
fn cp_row_hash(cps: &[Checkpoint], height: u64) -> Option<BlockHash> {
    cps.iter().find(|c| c.height == height).map(|c| c.hash)
}

#[cfg(test)]
mod tests {
    //! P4F-20: `net_tip` keys the PoW window off the **lower quartile** of
    //! the per-peer announced heights (the owner's 11-08 decision) — sorted
    //! ascending, one entry per peer, index `(n − 1) / 4` (n ≤ 4 keeps the
    //! lowest, as before), capped by the run's quorum target; a consensus
    //! height, when present, still wins. These fail on the pre-fix tree
    //! (lowest announced height) wherever the rule changes: one laggard,
    //! four laggards, the > 3/4-ahead boundary, and consensus.

    use super::*;

    /// The honest tip the majority of the peers announce.
    const T: u64 = 1_000_000;
    /// A realistic laggard height (50 behind the honest tip).
    const LAG: u64 = T - 50;
    /// A peer announcing 0 (at genesis).
    const ZERO: u64 = 0;
    /// Catch-up local tip, far below the announced heights: no eligible
    /// tips, so `decide` reaches no consensus (the runs this rule serves).
    const COLD_LOCAL: u64 = T - 1000;

    fn peer(host: &str, height: u64) -> PeerTip {
        PeerTip {
            endpoint: Endpoint {
                host: host.to_string(),
                port: 10226,
            },
            height,
        }
    }

    /// `count` peers at `height`, each in its own /16 (`{base+i}.1.0.1`).
    fn distinct_16s(height: u64, base: u8, count: usize) -> Vec<PeerTip> {
        (0..count)
            .map(|i| peer(&format!("{}.1.0.1", base + i as u8), height))
            .collect()
    }

    /// `count` peers at `height`, all inside ONE /16 (99.0.x) — no quorum
    /// can form at that height.
    fn one_16(height: u64, count: usize) -> Vec<PeerTip> {
        (1..=count)
            .map(|i| peer(&format!("99.0.0.{i}"), height))
            .collect()
    }

    fn decide(tips: &[PeerTip], local: u64) -> TipDecision {
        TipAgreement::default().decide(tips, local)
    }

    fn net_tip(tips: &[PeerTip], local: u64) -> u64 {
        let d = decide(tips, local);
        assert!(d.consensus.is_none(), "test expects no consensus");
        SyncDriver::<TcpSegmentFetcher>::net_tip(&d, tips, local)
    }

    #[test]
    fn one_laggard_keeps_the_honest_tip() {
        // 17 peers: sixteen at T, one announcing 0. Index 4 of 17 is T —
        // the laggard no longer collapses the window (11-08 19:13 mainnet
        // run: 67 s, every batch through the synchronous gate).
        let mut tips = distinct_16s(T, 10, 16);
        tips.push(peer("1.1.0.1", ZERO));
        assert_eq!(net_tip(&tips, COLD_LOCAL), T);
    }

    #[test]
    fn four_laggards_keep_the_honest_tip() {
        // 17 peers: thirteen at T, four at 0. Index 4 of 17 is the first
        // T — a quarter of the peers may lag without slowing the sync.
        let mut tips = distinct_16s(T, 10, 13);
        for h in ["1.1.0.1", "2.1.0.1", "3.1.0.1", "4.1.0.1"] {
            tips.push(peer(h, ZERO));
        }
        assert_eq!(net_tip(&tips, COLD_LOCAL), T);
    }

    #[test]
    fn five_laggards_drag_the_window_to_themselves() {
        // 17 peers: twelve at T, five at LAG. Index 4 of 17 is a laggard —
        // erring low only costs speed, so the window follows them.
        let mut tips = distinct_16s(T, 10, 12);
        for h in ["1.1.0.1", "2.1.0.1", "3.1.0.1", "4.1.0.1", "5.1.0.1"] {
            tips.push(peer(h, LAG));
        }
        assert_eq!(net_tip(&tips, COLD_LOCAL), LAG);
    }

    #[test]
    fn ahead_majority_below_three_quarters_does_not_inflate() {
        // 17 peers: five at T, twelve at T + 1000. Index 4 of 17 is T —
        // the honest tip stands while fewer than three quarters announce
        // above it (the old lowest-tip rule already stood here).
        let mut tips = distinct_16s(T, 10, 5);
        tips.extend(distinct_16s(T + 1000, 20, 12));
        assert_eq!(net_tip(&tips, COLD_LOCAL), T);
    }

    #[test]
    fn more_than_three_quarters_ahead_keys_the_window_high() {
        // Documented boundary (P4F-20): 17 peers, four at T and thirteen
        // at T + 1000 — more than three quarters above the real tip, on
        // distinct /16s so their height is also the quorum target. Index
        // 4 of 17 is T + 1000: erring high lets the real last 720 skip the
        // synchronous gate, but only at that level of agreement.
        let mut tips = distinct_16s(T, 10, 4);
        tips.extend(distinct_16s(T + 1000, 20, 13));
        assert_eq!(net_tip(&tips, COLD_LOCAL), T + 1000);
    }

    #[test]
    fn quartile_capped_at_the_quorum_target() {
        // Same shape as the boundary above, but all thirteen ahead peers
        // sit in ONE /16: their height is not quorum-backed, so the target
        // stays at T and caps the quartile. The window never keys above
        // the run's quorum target.
        let mut tips = distinct_16s(T, 10, 4);
        tips.extend(one_16(T + 1000, 13));
        assert_eq!(net_tip(&tips, COLD_LOCAL), T);
    }

    #[test]
    fn consensus_height_wins_over_the_quartile() {
        // Local tip at T (caught up): sixteen eligible peers on distinct
        // /16s within the ±2 band plus one stale peer 10 behind → synced,
        // consensus Some(T). The quartile path is bypassed entirely.
        let mut tips = distinct_16s(T, 10, 16);
        tips.push(peer("1.1.0.1", T - 10));
        let d = decide(&tips, T);
        assert_eq!(d.consensus, Some(T), "precondition: consensus reached");
        assert_eq!(SyncDriver::<TcpSegmentFetcher>::net_tip(&d, &tips, T), T);
    }

    #[test]
    fn no_tips_use_the_fallback() {
        // Nothing announced: the fallback, unchanged. (The cap cannot
        // bind: when nothing was announced `decide` targets the caller's
        // own tip — the same value the driver passes as the fallback.
        // `TipDecision` is built directly because `decide` itself
        // overflows on an empty tip list — tip_agreement.rs:142 — which
        // this card does not touch.)
        let tips: Vec<PeerTip> = Vec::new();
        let d = TipDecision {
            target: T,
            ..Default::default()
        };
        assert_eq!(SyncDriver::<TcpSegmentFetcher>::net_tip(&d, &tips, T), T);
    }

    #[test]
    fn four_or_fewer_peers_keep_the_lowest() {
        // n ≤ 4: index `(n − 1) / 4` is 0 — the lowest announced height,
        // exactly as before the fix.
        let mut tips = distinct_16s(T, 10, 3);
        tips.push(peer("1.1.0.1", ZERO));
        assert_eq!(net_tip(&tips, COLD_LOCAL), ZERO);
    }
}
