//! PoW verification policy engine (PLAN §5.5, ADR-0002 — card P2-A4).
//!
//! The PLAN §5.5 policy table as a real engine over the GhostRider
//! hasher:
//!
//! | Header | Verification |
//! |---|---|
//! | Pre-checkpoint | Linkage (P2-A2) + the DGW nBits check only, at the gate. Full PoW happens **once**, at gen-checkpoints build time (P2-A5-2) — not per header during sync. |
//! | Last `TIP_WINDOW` headers and every new header | **Always** full GhostRider PoW **synchronously**, before the header counts toward "synced". |
//! | Other post-checkpoint headers | **All** verified in the background (audit mode, [`pool::AuditPool`]), newest first. No sampling — ADR-0002's `SAMPLE = 1/32` stays dormant until its re-measure clause triggers. |
//!
//! The nBits (bad-diffbits) check runs on **every** header — pre- and
//! post-checkpoint, before any GhostRider gate — via P2-A3's
//! [`difficulty::next_work_required`] engine (Core's bad-diffbits rule:
//! `header.nBits == next_work_required(previous window)`).
//!
//! Core's timestamp rules run in the same synchronous gate, beside the
//! nBits check and before any GhostRider gate (`ContextualCheckBlockHeader`,
//! validation.cpp @ 458a069): **time-too-old** (`time > median time past`,
//! the window anchored at the parent — `GetMedianTimePast`) only where the
//! full 11-ancestor window is known or the chain truly starts there — an
//! honest peer never serves such a header, so it still bans the serving
//! peer; and **time-too-new** for tip-window headers (`time <= wall clock +
//! [MAX_FUTURE_BLOCK_TIME] + [DEFAULT_MAX_TIME_ADJUSTMENT]` — the room for
//! Core's adjusted time to follow the peers' clocks). time-too-new is
//! Core's `state.Invalid(false)` (DoS 0) and **never** bans: a slow local
//! clock would otherwise make every honest header look "from the future"
//! and ban every honest peer. The round ends at the last good header; a
//! later round asks again.
//!
//! The hasher sits behind the [`PowHasher`] seam: production wraps
//! `rl_ghostrider::pow_hash` (ADR-0002 measured basis: 29.7 H/s
//! 1-thread); unit tests inject a fake shim (the real ~30 ms/hash path
//! is too slow for unit tests — the smoke test in `tests/pow_policy.rs`
//! runs the real `pow_hash` on three real headers to prove the seam is
//! honest).
//!
//! A bad-diffbits or bad-PoW verification bans the peer that served the
//! header (via the [`PeerBanHook`] trait — P2-A1 supplies the production
//! implementation, so this crate does not depend on it), the branch is
//! dropped, and the sync driver (P2-A5) resyncs from another peer. A
//! time-too-new refusal bans nothing (Core's DoS 0): the round ends at
//! the last good header and a later round re-requests.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
use rl_primitives::block::{BlockHeader, target_from_bits};
use rl_primitives::encoding::{Encodable, Encoder};
use ruint::Uint;

use crate::params::NetworkParams;
use crate::pow::difficulty::next_work_required;
use crate::pow::pool::{AuditItem, AuditPool, ItemResult, PoolBuildError};
use crate::pow::{CompactTarget, HeaderMeta};

type U256 = Uint<256, 4>;

/// Proof-of-work hash oracle seam (P2-A4).
///
/// Production wraps `rl_ghostrider::pow_hash`; tests inject a fake — the
/// policy wiring is what the unit tests prove, and the seam itself is
/// proven honest by the smoke test in `tests/pow_policy.rs` (real
/// `pow_hash` vs the Core-computed vectors).
pub trait PowHasher: Send + Sync {
    /// GhostRider PoW hash of the serialized 80-byte header, in
    /// **stored (little-endian, wire) order** — the bytes Core compares
    /// against `target(nBits)` (byte order per ADR-0002).
    fn pow_hash(&self, header: &[u8; 80]) -> [u8; 32];

    /// This thread has no more hashes for now: give back what it keeps
    /// between them.
    fn rest(&self) {}
}

/// Peer ban-hook seam: a failed verification bans the serving peer.
/// P2-A1 supplies the production implementation (rl-p2p); A4 depends
/// only on this trait, defined here in `rl-spv`.
pub trait PeerBanHook: Send + Sync {
    /// Ban `peer` (an identifier, e.g. `ip:port`) for serving a header
    /// that failed GhostRider PoW at `height`.
    fn ban(&self, peer: &str, height: u64);
}

/// Core's `CheckProofOfWork` comparison (src/primitives/transaction.h
/// @ 458a069): the stored-order (LE) hash must be `<= target(nBits)`.
/// Degenerate nBits expand to a zero target and fail closed.
pub fn pow_within_target(hash: &[u8; 32], bits: u32) -> bool {
    U256::from_le_bytes(*hash) <= U256::from_be_bytes(target_from_bits(bits))
}

/// Core's `MAX_FUTURE_BLOCK_TIME` (src/chain.h:24-25 @ 458a069): the
/// maximum by which a block timestamp may exceed the network time
/// before the block is refused as time-too-new.
///
/// Raptoreum uses **15 minutes** (`15 * 60`) — not Bitcoin's 2 hours
/// (`2 * 60 * 60`, the value the P6-F010 card body quoted from the
/// Bitcoin lineage). Rule 11: Core wins; see `docs/spec/ERRATA.md`.
pub const MAX_FUTURE_BLOCK_TIME: i64 = 15 * 60;

/// Core's `DEFAULT_MAX_TIME_ADJUSTMENT` (src/timedata.h:13 @ 458a069):
/// the largest offset (in seconds) by which Core's `GetAdjustedTime()`
/// may differ from the wall clock — the peer-clock median offset is
/// clamped to ± this value (timedata.cpp:81, `-maxtimeadjustment`).
///
/// The wallet has no adjusted time: it reads the wall clock. So the
/// time-too-new cap adds this room on top of [`MAX_FUTURE_BLOCK_TIME`] —
/// a header that a Core node with the largest allowed adjustment accepts
/// is never refused here (P6-F010-F1: without the room, a computer whose
/// clock is more than 15 minutes slow would refuse every honest new
/// header as "from the future").
pub const DEFAULT_MAX_TIME_ADJUSTMENT: i64 = 70 * 60;

/// The wall clock in seconds since the Unix epoch — the wallet's
/// stand-in for Core's `GetAdjustedTime()` (the median of peer clocks):
/// this crate has no peer-clock consensus at this layer and reads the
/// local clock the same way its spork checks do (`now_unix()`).
///
/// A clock reading before the epoch (clock broken backwards) reports
/// the epoch itself; the time-too-old rule then bounds what passes.
pub fn wall_time() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Core's `GetMedianTimePast` (src/chain.h:282-293 @ 458a069), over the
/// parent's window: the median of the up-to-11 preceding header times
/// (the direct parent first, walking back; fewer at the chain start),
/// sorted ascending, Core's index `len / 2` (chain.h:292).
///
/// `None` when there is no parent (the header at genesis — Core runs
/// the contextual check only against a `pindexPrev`).
pub fn median_time_past(prior: &[HeaderMeta]) -> Option<u64> {
    let window: Vec<u64> = prior
        .iter()
        .rev()
        .take(11)
        .map(|m| u64::from(m.time))
        .collect();
    if window.is_empty() {
        return None;
    }
    let mut w = window;
    w.sort_unstable();
    // Core's index (chain.h:292: `pbegin[(pend - pbegin) / 2]`) — for even
    // window lengths this is the upper of the two middle elements.
    Some(w[w.len() / 2])
}

/// Core's timestamp rules from `ContextualCheckBlockHeader`
/// (validation.cpp:3991-4001 @ 458a069), in Core's order — the rules the
/// synchronous gate runs beside the bad-diffbits check:
///
/// 1. **time-too-old** (every header with a parent, but only where the
///    rule is honest — see below): `time <= median time past` is refused;
///    the window is anchored at the parent, so a header must strictly
///    beat the median of the previous headers.
/// 2. **time-too-new** (tip-window headers only — see
///    [`PolicyError::TimeTooNew`] for the scoping): `time > wall clock +
///    [`MAX_FUTURE_BLOCK_TIME`] + [`DEFAULT_MAX_TIME_ADJUSTMENT`]` is
///    refused (Core: `> nAdjustedTime + MAX_FUTURE_BLOCK_TIME`; the
///    wallet has no adjusted time, so the cap carries the room Core's
///    adjusted time gets for the peers' clocks). Never bans the serving
///    peer (Core: `state.Invalid(false)`, DoS 0) — one log line per
///    refusal records the header's time and the local clock.
///
/// The time-too-old window rule (P6-F010-F1): Core compares against the
/// median of the up-to-11 preceding headers — fewer only at the chain
/// start, where fewer exist. Below a checkpoint base the wallet holds
/// fewer than 11 ancestors because of the cold start, not the chain: a
/// short median can sit above Core's full 11-median, so running the rule
/// there could refuse a valid header and ban an honest peer. The rule
/// therefore runs only when all 11 ancestors are known, or the chain
/// truly starts there (the header sits below the 11th height, so fewer
/// predecessors exist — Core runs the short window itself at genesis).
pub fn check_header_time(
    height: u64,
    time: u32,
    prior: &[HeaderMeta],
    in_tip_window: bool,
    wall: i64,
) -> Result<(), PolicyError> {
    // time-too-old: the full 11-ancestor window, or the chain start
    // (height < 11 ⇒ fewer predecessors exist, as in Core's genesis).
    let window_honest = prior.len() >= 11 || height < 11;
    if window_honest
        && let Some(median) = median_time_past(prior)
        && u64::from(time) <= median
    {
        return Err(PolicyError::TimeTooOld {
            height,
            time,
            median,
        });
    }
    if in_tip_window {
        let max_allowed = wall + MAX_FUTURE_BLOCK_TIME + DEFAULT_MAX_TIME_ADJUSTMENT;
        if i64::from(time) > max_allowed {
            // DoS 0: refuse the header, never ban the peer — the round
            // ends at the last good header and a later round asks again
            // (a slow local clock must not ban every honest peer).
            eprintln!(
                "time-too-new: header at height {height} has time {time}, local clock is {wall} \
                 (cap {max_allowed}) — refused without banning the serving peer"
            );
            return Err(PolicyError::TimeTooNew {
                height,
                time,
                max_allowed: max_allowed as u64,
            });
        }
    }
    Ok(())
}

/// A header rejected at the synchronous gate, or a background failure
/// surfaced by [`PowPolicy::collect`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PolicyError {
    /// bad-diffbits: `header.bits != next_work_required(parent window)`
    /// (A3's engine computes the expectation).
    #[error("height {height}: nBits 0x{actual:08x} != expected {expected} (bad-diffbits)")]
    BadNBits {
        /// Header height.
        height: u64,
        /// The header's actual nBits.
        actual: u32,
        /// The nBits A3's difficulty engine expects.
        expected: CompactTarget,
    },
    /// GhostRider PoW failed: `hash > target(nBits)`.
    #[error("height {height}: GhostRider PoW failed (bad proof-of-work)")]
    BadPoW {
        /// Header height.
        height: u64,
    },
    /// time-too-old (Core's `ContextualCheckBlockHeader`, validation.cpp
    /// 3991-3995 @ 458a069): the header's `nTime` is not strictly greater
    /// than the parent's median time past (`GetMedianTimePast`,
    /// src/chain.h:282-293 @ 458a069 — up to 11 preceding headers, the
    /// direct parent first; fewer only at the chain start, where fewer
    /// exist). The rule runs only there — below a checkpoint base the
    /// window is short from the cold start and is skipped (P6-F010-F1).
    /// An honest peer never serves such a header, so the serving peer is
    /// banned.
    #[error("height {height}: time-too-old (block's timestamp is too early {time} {median})")]
    TimeTooOld {
        /// Header height.
        height: u64,
        /// The header's `nTime` (seconds).
        time: u32,
        /// The parent's median time past.
        median: u64,
    },
    /// time-too-new (Core's `ContextualCheckBlockHeader`, validation.cpp
    /// 3997-4001 @ 458a069): a tip-window header's `nTime` exceeds the
    /// wall clock plus [`MAX_FUTURE_BLOCK_TIME`] plus
    /// [`DEFAULT_MAX_TIME_ADJUSTMENT`]. Core bounds every contextual
    /// block by `nAdjustedTime + MAX_FUTURE_BLOCK_TIME`; the wallet
    /// scopes the rule to tip-window headers (historical headers below
    /// the tip are already accepted and cannot be a peer-fabrication
    /// signal), uses the wall clock as its stand-in for Core's
    /// median-of-peer-clocks `GetAdjustedTime` (this crate's established
    /// pattern — the spork checks use `now_unix()` the same way), and
    /// adds the adjustment room so a header a Core node with the
    /// largest allowed adjustment accepts is never refused (P6-F010-F1).
    /// Core refuses with `state.Invalid(false)` — DoS 0: the serving
    /// peer is **not** banned (a slow local clock would otherwise ban
    /// every honest peer); the round ends at the last good header.
    #[error(
        "height {height}: time-too-new (block timestamp too far in the future {time} {max_allowed})"
    )]
    TimeTooNew {
        /// Header height.
        height: u64,
        /// The header's `nTime` (seconds).
        time: u32,
        /// The largest allowed time: wall clock plus [`MAX_FUTURE_BLOCK_TIME`]
        /// plus [`DEFAULT_MAX_TIME_ADJUSTMENT`] — the 70-minute room for the
        /// peers' clocks that Core's adjusted-time cap carries.
        max_allowed: u64,
    },
    /// Serializing the header to its 80-byte PoW preimage failed.
    #[error("header serialization failed: {0}")]
    Serialize(String),
}

impl PolicyError {
    /// The failed header's height when the error carries one (the
    /// `Serialize` arm reports a serialization failure of a fixed-width
    /// header — structurally unreachable — and carries no height).
    pub fn height(&self) -> Option<u64> {
        match self {
            Self::BadNBits { height, .. }
            | Self::BadPoW { height }
            | Self::TimeTooOld { height, .. }
            | Self::TimeTooNew { height, .. } => Some(*height),
            Self::Serialize(_) => None,
        }
    }
}

/// §5.5 classification of one header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderClass {
    /// Below the newest embedded checkpoint: the gate enforces linkage +
    /// the nBits (DGW) check only. Full PoW happens once, at
    /// gen-checkpoints build time (P2-A5-2). In paranoid mode this class
    /// becomes [`HeaderClass::Audit`] (the background pass covers it too).
    PreCheckpoint,
    /// Inside the tip window (last `TIP_WINDOW` headers) or a new header:
    /// full GhostRider PoW **synchronously**, before the header counts
    /// toward "synced".
    TipWindow,
    /// Post-checkpoint and outside the tip window: full GhostRider PoW in
    /// the **background** (audit mode, newest first) via
    /// [`crate::pow::pool::AuditPool`].
    Audit,
}

/// Gate inputs for one header.
#[derive(Debug, Clone, Copy)]
pub struct SyncContext<'a> {
    /// Policy parameters for this network (PLAN §5.13 —
    /// [`crate::params`]).
    pub params: &'a NetworkParams,
    /// Parent-chain window: up to 61 preceding headers, oldest first, the
    /// direct parent last. Feeds the bad-diffbits check (the
    /// [`next_work_required`] contract — the full slice) and Core's
    /// time-too-old check (the last 11, the parent's median window).
    /// Empty at genesis.
    pub prior: &'a [HeaderMeta],
    /// Current best (tip) height — the reference for the tip-window
    /// test.
    pub tip_height: u64,
}

impl SyncContext<'_> {
    /// Height of the header being verified: parent height + 1 (P2-A2's
    /// linkage invariant), or 0 (genesis) with no parent.
    pub fn header_height(&self) -> u64 {
        self.prior.last().map_or(0, |m| m.height + 1)
    }
}

/// The §5.5 policy engine.
#[derive(Debug, Clone, Copy)]
pub struct PolicyEngine {
    /// Paranoid mode (off by default): audit mode verifies everything,
    /// including pre-checkpoint headers, in the background.
    paranoid: bool,
}

impl PolicyEngine {
    /// Build the engine; `paranoid` enables background pre-checkpoint
    /// coverage.
    pub const fn new(paranoid: bool) -> Self {
        Self { paranoid }
    }

    /// Whether paranoid mode is on.
    pub fn is_paranoid(&self) -> bool {
        self.paranoid
    }

    /// Classify a header (PLAN §5.5 rows 1–3 + the paranoid row).
    pub fn classify(&self, ctx: &SyncContext) -> HeaderClass {
        let height = ctx.header_height();
        if height < ctx.params.newest_checkpoint_height {
            return if self.paranoid {
                HeaderClass::Audit
            } else {
                HeaderClass::PreCheckpoint
            };
        }
        // "Last TIP_WINDOW headers": heights (tip − TIP_WINDOW + 1)..=tip.
        if height > ctx.tip_height.saturating_sub(ctx.params.tip_window) {
            HeaderClass::TipWindow
        } else {
            HeaderClass::Audit
        }
    }

    /// Synchronous gate — runs for **every** received header, before it
    /// counts toward "synced" (and before it enters the store):
    ///
    /// 1. **bad-diffbits** (every header, pre- and post-checkpoint,
    ///    before any GhostRider gate): `header.bits ==
    ///    next_work_required(parent window)` via P2-A3's engine.
    /// 2. **Core's timestamp rules** ([`check_header_time`] — the
    ///    `ContextualCheckBlockHeader` pair beside the bad-diffbits
    ///    check): time-too-old where the 11-ancestor window is complete
    ///    (or the chain starts), then time-too-new for tip-window
    ///    headers — a time-too-new refusal never bans the peer.
    /// 3. **full GhostRider PoW** only when the header classifies as
    ///    [`HeaderClass::TipWindow`] (row 2).
    ///
    /// Returns the classification so the caller can enqueue
    /// [`HeaderClass::Audit`] headers onto [`crate::pow::pool::AuditPool`].
    pub fn verify_sync(
        &self,
        hasher: &dyn PowHasher,
        header: &BlockHeader,
        ctx: &SyncContext,
    ) -> Result<HeaderClass, PolicyError> {
        let height = ctx.header_height();

        // (1) nBits check — every header, before any GhostRider gate.
        let expected = next_work_required(ctx.prior, &ctx.params.pow);
        if header.bits != expected.0 {
            return Err(PolicyError::BadNBits {
                height,
                actual: header.bits,
                expected,
            });
        }

        // (2) Timestamp rules — Core's ContextualCheckBlockHeader order:
        // time-too-old (every header with a parent), then time-too-new
        // (tip-window headers only).
        let class = self.classify(ctx);
        check_header_time(
            height,
            header.time,
            ctx.prior,
            class == HeaderClass::TipWindow,
            wall_time(),
        )?;

        // (3) GhostRider gate — the synchronous path is the tip window.
        if class == HeaderClass::TipWindow {
            let preimage = header_bytes(header)?;
            let h = hasher.pow_hash(&preimage);
            if !pow_within_target(&h, header.bits) {
                return Err(PolicyError::BadPoW { height });
            }
        }
        Ok(class)
    }

    /// Background verification of one header (row 3 / paranoid row) —
    /// what [`crate::pow::pool::AuditPool`] runs per item: the full GhostRider PoW.
    pub fn verify_background(
        &self,
        hasher: &dyn PowHasher,
        header: &[u8; 80],
        bits: u32,
        height: u64,
    ) -> Result<(), PolicyError> {
        let h = hasher.pow_hash(header);
        if pow_within_target(&h, bits) {
            Ok(())
        } else {
            Err(PolicyError::BadPoW { height })
        }
    }
}

/// Serialize a header to its 80-byte wire form (the PoW preimage).
pub fn header_bytes(header: &BlockHeader) -> Result<[u8; 80], PolicyError> {
    let mut enc = Encoder::new();
    header
        .encode(&mut enc)
        .map_err(|e| PolicyError::Serialize(e.to_string()))?;
    let bytes = enc.finish();
    let len = bytes.len();
    bytes
        .try_into()
        .map_err(|_| PolicyError::Serialize(format!("expected 80 header bytes, got {len}")))
}

/// One header that failed background verification (the ban hook has
/// already fired for it).
#[derive(Debug, Clone)]
pub struct AuditFailure {
    /// The height that failed PoW.
    pub height: u64,
    /// The peer that served it (already banned).
    pub peer: String,
}

/// A drained batch outcome; empty `failures` means the batch is fully
/// clean.
#[derive(Debug, Clone)]
pub struct AuditOutcome {
    /// Batch id (as passed to [`PowPolicy::audit`]).
    pub id: u64,
    /// Headers that passed PoW in this batch (P3-H2: the audit drain
    /// counts them for its summary).
    pub passed: usize,
    /// The heights that passed PoW in this batch, ascending (P4F-18: the
    /// driver's mark ratchet extends the verified prefix over exactly
    /// these — an outcome may settle in a *later* run than the one that
    /// enqueued its batch, so the outcome carries its own heights rather
    /// than the driver tracking them per batch id).
    pub passed_heights: Vec<u64>,
    /// Failed headers (bans already fired). Non-empty ⇒ drop the branch
    /// and resync from another peer (the driver's job — P2-A5).
    pub failures: Vec<AuditFailure>,
}

/// The background-audit result of one sync run, captured at the audit
/// drain (PLAN §5.5). The §5.13 disagreement-extra fetch happens *after*
/// the drain: its audits settle at a later drain (in live mode the pool
/// outlives each pass, so the next pass's drain covers them) and are not
/// part of these counts.
///
/// P3-H3 consumes this to make `pow_verified_through` honest: when
/// `failed == 0 && unfinished == 0` the run's tip is fully audited;
/// otherwise the honest bound is below `lowest_unfinished`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditSummary {
    /// Audit-class headers enqueued by this run (up to the drain).
    pub queued: u64,
    /// Headers that passed the background PoW in settled batches.
    pub passed: u64,
    /// Headers that failed PoW (the driver rolled the store back below
    /// the lowest failing height).
    pub failed: u64,
    /// Queued headers still unverified at the drain deadline.
    pub unfinished: u64,
    /// Lowest still-unverified height (`None` when `unfinished == 0`).
    pub lowest_unfinished: Option<u64>,
}

/// One header of a [`PowPolicy::verify_batch_sync`] batch: the header
/// plus the gate context the sequential [`PowPolicy::verify_sync`] would
/// have been called with for it.
#[derive(Debug, Clone, Copy)]
pub struct SyncBatchItem<'a> {
    /// The header being verified (its height is
    /// [`SyncContext::header_height`]).
    pub header: &'a BlockHeader,
    /// Gate inputs (network params, difficulty window, tip height).
    pub ctx: SyncContext<'a>,
}

/// The full §5.5 policy: the synchronous gate + the background audit
/// pool + the ban hook. The sync driver (P2-A5) consumes this object.
///
/// The tip-window gate runs on a **dedicated** rayon pool of at most
/// eight threads (the `tip` field, sized by
/// `pow::pool::tip_window_threads`), separate from the [`AuditPool`]:
/// the synchronous gate must not wait behind audit work (ADR-0002), so
/// the two pools never contend. The audit pool keeps its `max(1,
/// cores − 2)` sizing for the background pass.
#[derive(Clone)]
pub struct PowPolicy {
    engine: PolicyEngine,
    pool: Arc<AuditPool>,
    ban: Arc<dyn PeerBanHook>,
    /// Dedicated tip-window gate pool (see the type docs).
    tip: Arc<rayon::ThreadPool>,
    /// P4F-11 (Fable F021): the fork point of the truncation performed
    /// this run (`LiveNet::resolve_fork` — a verified more-work fork
    /// follow, or the quorum rollback of the `invalidateblock` shape).
    /// While set, [`Self::collect`] ignores settled items strictly above
    /// it: they are orphaned audits of the abandoned branch — neither
    /// their pass nor their failure moves the store, and the ban hook
    /// does not fire (its serving peer is not at fault; its branch was
    /// abandoned, not dishonest). The pool's own [`AuditPool::drop_range`]
    /// cancels items still pending at truncation; this floor covers the
    /// items that settle between the truncation and the drain.
    /// `None` outside a truncation run, so bulk-sync audit accounting is
    /// untouched.
    fork_floor: Arc<Mutex<Option<u64>>>,
}

impl PowPolicy {
    /// Assemble the policy from its three seams; the tip-window gate
    /// pool is built with `pow::pool::tip_window_threads` threads.
    pub fn new(
        engine: PolicyEngine,
        pool: AuditPool,
        ban: Arc<dyn PeerBanHook>,
    ) -> Result<Self, PoolBuildError> {
        Self::with_tip_threads(engine, pool, ban, super::pool::tip_window_threads())
    }

    /// [`Self::new`] with an explicit tip-window gate thread count
    /// (tests pin it; minimum 1).
    pub fn with_tip_threads(
        engine: PolicyEngine,
        pool: AuditPool,
        ban: Arc<dyn PeerBanHook>,
        tip_threads: usize,
    ) -> Result<Self, PoolBuildError> {
        let tip = rayon::ThreadPoolBuilder::new()
            .num_threads(tip_threads.max(1))
            .build()
            .map_err(|e| PoolBuildError(e.to_string()))?;
        Ok(Self {
            engine,
            pool: Arc::new(pool),
            ban,
            tip: Arc::new(tip),
            fork_floor: Arc::new(Mutex::new(None)),
        })
    }

    /// P4F-11 (Fable F021): arm the orphan filter before truncating the
    /// header store at `fork`. Settled audit items strictly above the
    /// fork belong to the abandoned branch; [`Self::collect`] discards
    /// them — no ban, no failure (a failure among them must not roll the
    /// store back into the new branch). Call on every truncation path;
    /// [`Self::clear_fork_floor`] disarms it once the run's drain is done.
    pub fn arm_fork_floor(&self, fork: u64) {
        *self
            .fork_floor
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(fork);
    }

    /// Disarm [`Self::arm_fork_floor`] (the truncation run is over; bulk
    /// sync resumes normal audit accounting).
    pub fn clear_fork_floor(&self) {
        *self
            .fork_floor
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Synchronous gate for an arriving header (rows 1–2). An error means
    /// reject: before "synced", before the store. A whole received batch
    /// is gated through [`Self::verify_batch_sync`] instead (the cheap
    /// checks stay sequential; the tip-window PoW runs parallel).
    pub fn verify_sync(
        &self,
        header: &BlockHeader,
        ctx: &SyncContext,
    ) -> Result<HeaderClass, PolicyError> {
        self.engine.verify_sync(self.pool.hasher(), header, ctx)
    }

    /// Synchronous gate for a whole received batch (rows 1–2, ADR-0002).
    ///
    /// The cheap per-header checks — bad-diffbits nBits, Core's timestamp
    /// rules ([`check_header_time`]), classification, the 80-byte
    /// serialization — run **in order**, exactly as calling
    /// [`Self::verify_sync`] per header would; then the full GhostRider
    /// PoW of every [`HeaderClass::TipWindow`] header runs **in parallel**
    /// on the dedicated tip-window pool (never more than eight threads —
    /// the wallet stays light).
    ///
    /// The outcome is identical to the sequential per-header gate: no
    /// header counts toward "synced" until its PoW is verified, and on a
    /// failure the **lowest** failing height is reported with the same
    /// error the sequential path would have returned (within one header,
    /// the nBits check precedes its PoW check, as in
    /// [`Self::verify_sync`]).
    ///
    /// Returns the per-header classification in batch order so the
    /// caller can enqueue [`HeaderClass::Audit`] headers onto the
    /// background pool.
    pub fn verify_batch_sync(
        &self,
        batch: &[SyncBatchItem],
    ) -> Result<Vec<HeaderClass>, PolicyError> {
        // Phase 1 — cheap, in order: bad-diffbits on every header (before
        // any GhostRider gate), Core's timestamp rules, classification,
        // tip-window preimages.
        // Per-header errors are recorded, not returned, so phase 3 can
        // report the lowest failing height — the sequential gate's
        // first-failure behaviour. One wall-clock snapshot for the whole
        // batch (the sequential gate reads it per header; the difference
        // is a second or two and never flips a verdict on honest data).
        let wall = wall_time();
        let mut classes: Vec<HeaderClass> = Vec::with_capacity(batch.len());
        let mut phase_err: Vec<Option<PolicyError>> = vec![None; batch.len()];
        let mut pw_jobs: Vec<Option<(u64, [u8; 80], u32)>> = Vec::with_capacity(batch.len());
        for (i, item) in batch.iter().enumerate() {
            let height = item.ctx.header_height();
            let expected = next_work_required(item.ctx.prior, &item.ctx.params.pow);
            if item.header.bits != expected.0 {
                // The sequential gate stops at this header: no class use,
                // no PoW job for it.
                phase_err[i] = Some(PolicyError::BadNBits {
                    height,
                    actual: item.header.bits,
                    expected,
                });
                classes.push(self.engine.classify(&item.ctx));
                pw_jobs.push(None);
                continue;
            }
            let class = self.engine.classify(&item.ctx);
            classes.push(class);
            // Timestamp rules in Core's order (time-too-old, then
            // time-too-new for tip-window headers) — beside the nBits
            // check, before any GhostRider job.
            if let Err(e) = check_header_time(
                height,
                item.header.time,
                item.ctx.prior,
                class == HeaderClass::TipWindow,
                wall,
            ) {
                phase_err[i] = Some(e);
                pw_jobs.push(None);
                continue;
            }
            if class == HeaderClass::TipWindow {
                match header_bytes(item.header) {
                    Ok(preimage) => pw_jobs.push(Some((height, preimage, item.header.bits))),
                    Err(e) => {
                        phase_err[i] = Some(e);
                        pw_jobs.push(None);
                    }
                }
            } else {
                pw_jobs.push(None);
            }
        }

        // Phase 2 — expensive, parallel: the full GhostRider PoW for the
        // tip-window subset on the dedicated gate pool (ADR-0002: the
        // 720-header window goes from ≈ 24 s on one thread to ≈ 5–8 s on
        // four).
        let pw_ok: Vec<Option<bool>> = self.tip.install(|| {
            pw_jobs
                .par_iter()
                .map(|job| {
                    job.map(|(_, preimage, bits)| {
                        pow_within_target(&self.pool.hasher().pow_hash(&preimage), bits)
                    })
                })
                .collect()
        });

        // Phase 3 — in order: the first (lowest-height) failure wins,
        // with the same error the sequential gate would have returned.
        for (i, ok) in pw_ok.iter().enumerate() {
            if let Some(e) = &phase_err[i] {
                return Err(e.clone());
            }
            if *ok == Some(false) {
                // Only tip-window headers have PoW jobs (phase 1), so a
                // false verdict always carries a height; the guard is
                // defensive, not reachable.
                let Some((height, _, _)) = pw_jobs[i] else {
                    continue;
                };
                return Err(PolicyError::BadPoW { height });
            }
        }
        Ok(classes)
    }

    /// The first batch id [`Self::audit`] would accept on this policy's
    /// pool — one past the highest id submitted so far (live or settled).
    /// A driver starting a new run against the same pool must start its
    /// audit sequence here: a reused id is dropped by the pool's
    /// idempotent re-enqueue guard, and the second pass's batch would
    /// otherwise never be background-verified.
    pub fn next_audit_id(&self) -> u64 {
        self.pool.next_audit_id()
    }

    /// Enqueue a batch of headers for background verification (row 3 /
    /// paranoid); verified newest-first.
    pub fn audit(&self, id: u64, items: Vec<AuditItem>) -> bool {
        self.pool.audit(id, items)
    }

    /// Fork drop / reorg: cancel pending audits for the orphaned height
    /// range (orphaned branches are abandoned — their results are never
    /// accepted).
    pub fn drop_range(&self, lo: u64, hi: u64) -> usize {
        self.pool.drop_range(lo, hi)
    }

    /// Wait for pending audits to settle; `None` waits indefinitely.
    /// Returns `false` if `timeout` elapsed first.
    pub fn wait_idle(&self, timeout: Option<Duration>) -> bool {
        self.pool.wait_idle_timeout(timeout)
    }

    /// Items still live in the pool (queued, not yet settled) — the
    /// audit drain's unfinished count (P3-H2).
    pub fn pending_items(&self) -> usize {
        self.pool.live_items()
    }

    /// Lowest height among live items — `None` when the pool is idle
    /// (P3-H2).
    pub fn lowest_pending_height(&self) -> Option<u64> {
        self.pool.lowest_live_height()
    }

    /// Every height still live in the pool, sorted (P3-H3-F1): the driver's
    /// stale-audit requeue (step 3b) skips these — re-enqueueing them with
    /// fresh batch ids would duplicate GhostRider work and stretch the drain
    /// deadline.
    pub fn live_heights(&self) -> Vec<u64> {
        self.pool.live_heights()
    }

    /// The settled audit verdicts in `lo..=hi` that [`Self::collect`] has
    /// not taken yet, keyed by exact preimage `(height, header, bits)`
    /// (P6-X66): the driver's stale-audit requeue (step 3b) skips a stored
    /// header whose identical bytes are among them, so finished work is
    /// not hashed twice. Read-only. Heights above an armed fork floor are
    /// left out, as `collect` ignores them: a header is skipped only when
    /// the next `collect` returns its verdict.
    pub fn settled_items(&self, lo: u64, hi: u64) -> BTreeSet<(u64, [u8; 80], u32)> {
        let floor = *self
            .fork_floor
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let hi = floor.map_or(hi, |fork| hi.min(fork));
        if lo > hi {
            return BTreeSet::new();
        }
        self.pool.completed_items(lo, hi)
    }

    /// Drain every settled batch — one outcome per batch, including clean
    /// ones (empty `failures`; their headers count in `passed`). For each
    /// header that failed PoW the ban hook fires exactly once (outcomes
    /// are drained, not polled). Non-empty `failures` means: drop the
    /// branch, resync from another peer (P2-A5).
    pub fn collect(&self) -> Vec<AuditOutcome> {
        // P4F-11 (Fable F021): read the run's fork floor once. Items
        // strictly above it settled while their branch was already
        // abandoned — orphaned audits (see the field docs).
        let floor = *self
            .fork_floor
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut outcomes = Vec::new();
        for batch in self.pool.drain_completed() {
            let mut passed = 0usize;
            let mut failures: Vec<AuditFailure> = Vec::new();
            let mut passed_heights: Vec<u64> = Vec::new();
            for it in batch.items {
                if matches!(floor, Some(fork) if it.item.height > fork) {
                    // Orphaned: above the truncation point. No ban, no
                    // failure, no count — the store already sits on
                    // the new branch and this audit's verdict (either
                    // way) must not move it.
                    continue;
                }
                if it.result == ItemResult::BadPoW {
                    self.ban.ban(&it.item.peer, it.item.height);
                    failures.push(AuditFailure {
                        height: it.item.height,
                        peer: it.item.peer,
                    });
                } else {
                    passed += 1;
                    passed_heights.push(it.item.height);
                }
            }
            passed_heights.sort_unstable();
            outcomes.push(AuditOutcome {
                id: batch.id,
                passed,
                passed_heights,
                failures,
            });
        }
        outcomes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pow::PowParams;

    struct ZeroHasher;
    impl PowHasher for ZeroHasher {
        fn pow_hash(&self, _header: &[u8; 80]) -> [u8; 32] {
            [0u8; 32]
        }
    }

    fn max_hasher() -> impl PowHasher {
        struct MaxHasher;
        impl PowHasher for MaxHasher {
            fn pow_hash(&self, _header: &[u8; 80]) -> [u8; 32] {
                [0xffu8; 32]
            }
        }
        MaxHasher
    }

    #[test]
    fn pow_boundary_is_inclusive_and_stored_order() {
        // target(0x2000ffff) = 0x00ffff * 2^232 (BE bytes).
        let be = target_from_bits(0x2000_ffff);
        assert_eq!(&be[..3], [0x00, 0xff, 0xff]);
        let mut le = [0u8; 32];
        le.copy_from_slice(&be);
        le.reverse(); // stored (LE) order

        // hash == target: passes (`<=`, Core's comparison).
        assert!(pow_within_target(&le, 0x2000_ffff));
        // hash == target + 1: fails.
        let mut bumped = le;
        for b in bumped.iter_mut() {
            if *b == 0xff {
                *b = 0;
            } else {
                *b += 1;
                break;
            }
        }
        assert!(!pow_within_target(&bumped, 0x2000_ffff));
        // Zero hash passes; the max hash fails; a degenerate nBits
        // (zero target) fails closed even for the zero hash… except the
        // zero hash itself, which is `0 <= 0`.
        assert!(pow_within_target(&[0u8; 32], 0x0000_0000));
        assert!(!pow_within_target(&[0xff; 32], 0x0000_0000));
        assert!(!pow_within_target(&[0xff; 32], 0x2000_ffff));
    }

    #[test]
    fn sync_gate_runs_pow_only_for_tip_window() {
        let params = crate::params::MAINNET;
        let tip = 1_400_000u64;
        // Prior window of 61 headers carrying one constant nBits.
        let w: Vec<HeaderMeta> = (tip - 61..tip)
            .map(|h| HeaderMeta {
                height: h,
                time: (h * 120) as u32,
                bits: 0x1d00_ffff,
            })
            .collect();
        let expected_bits = next_work_required(&w, &PowParams::MAINNET).0;

        let hdr = BlockHeader {
            version: 2,
            prev_block: rl_primitives::hash::Hash256::from_stored([9u8; 32]),
            merkle_root: rl_primitives::hash::Hash256::from_stored([10u8; 32]),
            time: (tip * 120) as u32,
            bits: expected_bits,
            nonce: 1,
        };
        let ctx = SyncContext {
            params: &params,
            prior: &w,
            tip_height: tip,
        };

        // Tip-window header: the gate runs the full PoW (zero hash passes).
        let engine = PolicyEngine::new(false);
        assert_eq!(
            engine.verify_sync(&ZeroHasher, &hdr, &ctx).unwrap(),
            HeaderClass::TipWindow
        );
        // Same header with a failing hash: rejected before "synced".
        assert!(matches!(
            engine.verify_sync(&max_hasher(), &hdr, &ctx).unwrap_err(),
            PolicyError::BadPoW { height: h } if h == tip
        ));

        // A pre-checkpoint header: nBits enforced, no GhostRider call at
        // all (even a max-hashing oracle is never invoked).
        let h_pre = 1_000u64;
        let w_pre: Vec<HeaderMeta> = (h_pre - 61..h_pre)
            .map(|h| HeaderMeta {
                height: h,
                time: (h * 120) as u32,
                bits: 0x1d00_ffff,
            })
            .collect();
        let bits_pre = next_work_required(&w_pre, &PowParams::MAINNET).0;
        let hdr_pre = BlockHeader {
            version: 2,
            prev_block: rl_primitives::hash::Hash256::from_stored([11u8; 32]),
            merkle_root: rl_primitives::hash::Hash256::from_stored([12u8; 32]),
            time: (h_pre * 120) as u32,
            bits: bits_pre,
            nonce: 1,
        };
        let ctx_pre = SyncContext {
            params: &params,
            prior: &w_pre,
            tip_height: tip,
        };
        assert_eq!(
            engine
                .verify_sync(&max_hasher(), &hdr_pre, &ctx_pre)
                .unwrap(),
            HeaderClass::PreCheckpoint
        );

        // Bad nBits is rejected on a pre-checkpoint header too — before
        // any GhostRider gate.
        let mut hdr_bad = hdr_pre;
        hdr_bad.bits = bits_pre ^ 1;
        assert!(matches!(
            engine.verify_sync(&max_hasher(), &hdr_bad, &ctx_pre).unwrap_err(),
            PolicyError::BadNBits { height: h, .. } if h == h_pre
        ));
    }

    fn ctx_for<'a>(
        params: &'a NetworkParams,
        prior: &'a [HeaderMeta],
        tip: u64,
    ) -> SyncContext<'a> {
        SyncContext {
            params,
            prior,
            tip_height: tip,
        }
    }

    #[test]
    fn tip_window_edges() {
        let params = crate::params::MAINNET;
        let tip = 1_400_000u64;
        let engine = PolicyEngine::new(false);
        // Window start: tip − 720 + 1 = 1_399_281 is in-window;
        // tip − 720 = 1_399_280 is not (→ Audit, post-checkpoint).
        let in_w = (1_399_281 - 61..1_399_281)
            .map(|h| HeaderMeta {
                height: h,
                time: h as u32,
                bits: 0x1d00_ffff,
            })
            .collect::<Vec<_>>();
        let out_w = (1_399_280 - 61..1_399_280)
            .map(|h| HeaderMeta {
                height: h,
                time: h as u32,
                bits: 0x1d00_ffff,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            engine.classify(&ctx_for(&params, &in_w, tip)),
            HeaderClass::TipWindow
        );
        assert_eq!(
            engine.classify(&ctx_for(&params, &out_w, tip)),
            HeaderClass::Audit
        );
    }

    /// P4F-11 (Fable F021): an audit that settles above the run's fork
    /// floor is orphaned (its branch was abandoned by the truncation) —
    /// `collect` discards it: no ban, no failure (a failure among them
    /// would roll the store back into the new branch), no pass count.
    /// Items at or below the floor still report normally; without a floor
    /// (bulk sync) the same items are reported.
    #[test]
    fn collect_ignores_orphaned_audits_above_the_fork_floor() {
        struct Recorder(Mutex<Vec<(String, u64)>>);
        impl PeerBanHook for Recorder {
            fn ban(&self, peer: &str, height: u64) {
                self.0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((peer.to_string(), height));
            }
        }

        let build =
            |peer: &'static str, heights: std::ops::Range<u64>| -> (PowPolicy, Arc<Recorder>) {
                let pool = AuditPool::with_threads(2, Arc::new(max_hasher())).unwrap();
                let ban = Arc::new(Recorder(Mutex::new(Vec::new())));
                let policy = PowPolicy::new(PolicyEngine::new(false), pool, ban.clone()).unwrap();
                let items = heights
                    .map(|h| AuditItem {
                        height: h,
                        header: [0u8; 80],
                        bits: 0x2000_ffff,
                        peer: peer.to_string(),
                    })
                    .collect::<Vec<_>>();
                assert!(policy.audit(1, items));
                (policy, ban)
            };

        // The orphaned batch: heights above the fork point the store was
        // truncated to. max_hasher fails every item — with a floor armed,
        // none of those failures may surface.
        let (policy, ban) = build("orphan-branch", 5_001..5_008);
        assert!(policy.wait_idle(Some(Duration::from_secs(10))));
        policy.arm_fork_floor(4_500);
        let outcomes = policy.collect();
        assert!(
            outcomes
                .iter()
                .all(|o| o.failures.is_empty() && o.passed == 0),
            "orphaned audits above the fork floor surface nothing"
        );
        assert!(
            ban.0.lock().unwrap().is_empty(),
            "no ban for the abandoned branch"
        );

        // Control: the identical items with no floor armed (bulk sync)
        // report their failures in full — the floor is the only change.
        let (policy, ban) = build("live-branch", 4_001..4_004);
        assert!(policy.wait_idle(Some(Duration::from_secs(10))));
        let outcomes = policy.collect();
        let failures: u64 = outcomes.iter().map(|o| o.failures.len() as u64).sum();
        assert_eq!(failures, 3, "unguarded drain reports every failure");
        assert_eq!(
            ban.0.lock().unwrap().len(),
            3,
            "unguarded drain bans every failure"
        );
    }

    /// P6-X66: `settled_items` lists the settled, uncollected verdicts by
    /// exact preimage within the asked range, leaves out heights above an
    /// armed fork floor (`collect` ignores those), and is read-only: the
    /// next `collect` still returns (and bans) every verdict.
    #[test]
    fn settled_items_is_read_only_and_follows_the_fork_floor() {
        struct Count(Mutex<u64>);
        impl PeerBanHook for Count {
            fn ban(&self, _peer: &str, _height: u64) {
                *self.0.lock().unwrap_or_else(PoisonError::into_inner) += 1;
            }
        }
        let pool = AuditPool::with_threads(2, Arc::new(max_hasher())).unwrap();
        let ban = Arc::new(Count(Mutex::new(0)));
        let policy = PowPolicy::new(PolicyEngine::new(false), pool, ban.clone()).unwrap();
        let item = |h: u64| {
            let mut header = [0u8; 80];
            header[0] = h as u8;
            (h, header, 0x2000_ffffu32)
        };
        let items = (10..20u64)
            .map(|h| {
                let (height, header, bits) = item(h);
                AuditItem {
                    height,
                    header,
                    bits,
                    peer: "10.9.0.1:10226".to_string(),
                }
            })
            .collect::<Vec<_>>();
        assert!(policy.audit(1, items));
        assert!(policy.wait_idle(Some(Duration::from_secs(10))));

        let want: BTreeSet<(u64, [u8; 80], u32)> = (12..=14).map(item).collect();
        assert_eq!(
            policy.settled_items(12, 14),
            want,
            "exact preimages, in range"
        );
        assert_eq!(policy.settled_items(0, 100).len(), 10);
        assert_eq!(
            policy.settled_items(0, 100).len(),
            10,
            "a look takes nothing"
        );

        policy.arm_fork_floor(15);
        let heights: Vec<u64> = policy
            .settled_items(0, 100)
            .iter()
            .map(|(h, _, _)| *h)
            .collect();
        assert_eq!(
            heights,
            (10..=15).collect::<Vec<_>>(),
            "nothing above the floor"
        );
        assert!(policy.settled_items(16, 100).is_empty());
        policy.clear_fork_floor();

        let failures: usize = policy.collect().iter().map(|o| o.failures.len()).sum();
        assert_eq!(failures, 10, "collect still gets every verdict");
        assert_eq!(*ban.0.lock().unwrap(), 10, "and bans each failure once");
        assert!(policy.settled_items(0, 100).is_empty(), "collected: gone");
    }

    // ----------------------------------------------------------------
    // P6-F010 — Core's timestamp rules in the synchronous gate:
    // time-too-old (every header with a parent) and time-too-new
    // (tip-window headers), in Core's order beside the bad-diffbits
    // check (`ContextualCheckBlockHeader`, validation.cpp:3991-4001
    // @ 458a069).
    // ----------------------------------------------------------------

    /// A 61-header parent window ending just below `tip`, times rising
    /// 120 s per height (Core's mainnet spacing, as in the tests above):
    /// the parent's median window (the last 11) has median
    /// `120 * (tip - 6)`.
    fn time_window(tip: u64) -> Vec<HeaderMeta> {
        (tip - 61..tip)
            .map(|h| HeaderMeta {
                height: h,
                time: (h * 120) as u32,
                bits: 0x1d00_ffff,
            })
            .collect()
    }

    fn header_with_time(time: u32, bits: u32) -> BlockHeader {
        BlockHeader {
            version: 2,
            prev_block: rl_primitives::hash::Hash256::from_stored([21u8; 32]),
            merkle_root: rl_primitives::hash::Hash256::from_stored([22u8; 32]),
            time,
            bits,
            nonce: 1,
        }
    }

    #[test]
    fn median_time_past_matches_core_window() {
        // Full window: 11 values, median index 5 → 120 * (tip - 6).
        let tip = 1_400_000u64;
        let w = time_window(tip);
        assert_eq!(median_time_past(&w), Some(120 * (tip - 6)));
        // Only the last 11 count: an extreme time among the older 50
        // must not move the median.
        let mut w2 = w.clone();
        w2[0].time = u32::MAX;
        assert_eq!(median_time_past(&w2), Some(120 * (tip - 6)));
        // Fewer at the chain start (Core: `pindex` runs out early).
        assert_eq!(median_time_past(&[]), None);
        let last = &w.last().unwrap();
        assert_eq!(
            median_time_past(std::slice::from_ref(last)),
            Some(u64::from(last.time))
        );
        // Two preceding: Core's index len / 2 = 1 → the LARGER of the two
        // (chain.h:292 — the pre-P6-SMALL1 code took (len − 1) / 2 = 0).
        let two = [
            HeaderMeta {
                height: 1,
                time: 1_000,
                bits: 0,
            },
            HeaderMeta {
                height: 2,
                time: 900,
                bits: 0,
            },
        ];
        assert_eq!(median_time_past(&two), Some(1_000));
        // Four preceding: sorted [500, 700, 800, 1_000], index 4 / 2 = 2 →
        // 800, the upper middle.
        let four = [
            HeaderMeta {
                height: 1,
                time: 800,
                bits: 0,
            },
            HeaderMeta {
                height: 2,
                time: 500,
                bits: 0,
            },
            HeaderMeta {
                height: 3,
                time: 1_000,
                bits: 0,
            },
            HeaderMeta {
                height: 4,
                time: 700,
                bits: 0,
            },
        ];
        assert_eq!(median_time_past(&four), Some(800));
    }

    #[test]
    fn time_too_old_at_or_below_median_refused_and_next_accepted() {
        let params = crate::params::MAINNET;
        let tip = 1_400_000u64;
        let w = time_window(tip);
        let bits = next_work_required(&w, &PowParams::MAINNET).0;
        let median = 120 * (tip - 6);
        let engine = PolicyEngine::new(false);

        // At the median and one second below it: refused (Core's rule is
        // strict — `nTime <= GetMedianTimePast(pindexPrev)` is invalid).
        for time in [median, median - 1] {
            let hdr = header_with_time(time as u32, bits);
            let ctx = ctx_for(&params, &w, tip);
            assert!(
                matches!(
                    engine.verify_sync(&ZeroHasher, &hdr, &ctx).unwrap_err(),
                    PolicyError::TimeTooOld { height: h, median: m, .. }
                        if h == tip && m == median
                ),
                "time {time} (median {median}) must be time-too-old"
            );
        }
        // The next one — one second above the median — is accepted.
        let hdr = header_with_time((median + 1) as u32, bits);
        let ctx = ctx_for(&params, &w, tip);
        assert_eq!(
            engine.verify_sync(&ZeroHasher, &hdr, &ctx).unwrap(),
            HeaderClass::TipWindow
        );
    }

    #[test]
    fn time_too_old_skipped_when_the_window_is_cold_started() {
        // P6-F010-F1: below a checkpoint base the wallet holds fewer
        // than 11 ancestors because of the cold start, not the chain.
        // The short median can sit above Core's full 11-median, so the
        // rule is skipped: a header below the short median passes
        // (pre-F1 it was refused — and the honest peer banned through
        // the driver's gate-failure ban).
        let params = crate::params::MAINNET;
        let tip = 1_400_000u64;
        let w = time_window(tip);
        // Cold-start shape: only the last 5 ancestors are known, while
        // the header's height (tip) is far past the 11th.
        let cold = &w[w.len() - 5..];
        let bits = next_work_required(cold, &PowParams::MAINNET).0;
        let median = median_time_past(cold).unwrap();
        let engine = PolicyEngine::new(false);

        // At the short median and one second below it: accepted — the
        // rule does not run on a cold-started window.
        for time in [median, median - 1] {
            let hdr = header_with_time(time as u32, bits);
            let ctx = ctx_for(&params, cold, tip);
            assert_eq!(
                engine.verify_sync(&ZeroHasher, &hdr, &ctx).unwrap(),
                HeaderClass::TipWindow,
                "time {time} (short median {median}) must pass a cold-started window"
            );
        }
    }

    #[test]
    fn time_too_old_runs_where_the_chain_starts() {
        // The chain truly starts there: the header sits below the 11th
        // height, so fewer predecessors exist — exactly Core's genesis,
        // which runs the short window itself. At the median refused,
        // one second above accepted.
        let params = crate::params::MAINNET;
        let engine = PolicyEngine::new(false);
        // Ancestors 0..4 (times rising 120 s per height); header at 5.
        let w: Vec<HeaderMeta> = (0..5)
            .map(|h| HeaderMeta {
                height: h,
                time: (h * 120) as u32,
                bits: 0x1d00_ffff,
            })
            .collect();
        let bits = next_work_required(&w, &PowParams::MAINNET).0;
        let median = median_time_past(&w).unwrap(); // 240

        for time in [median, median - 1] {
            let hdr = header_with_time(time as u32, bits);
            let ctx = ctx_for(&params, &w, 5);
            assert!(
                matches!(
                    engine.verify_sync(&ZeroHasher, &hdr, &ctx).unwrap_err(),
                    PolicyError::TimeTooOld { height: h, median: m, .. }
                        if h == 5 && m == median
                ),
                "time {time} (median {median}) must be time-too-old at the chain start"
            );
        }
        let hdr = header_with_time((median + 1) as u32, bits);
        let ctx = ctx_for(&params, &w, 5);
        assert_eq!(
            engine.verify_sync(&ZeroHasher, &hdr, &ctx).unwrap(),
            HeaderClass::PreCheckpoint
        );
    }

    #[test]
    fn time_too_new_beyond_core_cap_refused() {
        let params = crate::params::MAINNET;
        let tip = 1_400_000u64;
        let w = time_window(tip);
        let bits = next_work_required(&w, &PowParams::MAINNET).0;
        let engine = PolicyEngine::new(false);
        // Read the wall once; every later read inside the gate is ≥ it,
        // which only widens what passes (the boundary cases below stay
        // decisive either way).
        let wall = wall_time();
        // The cap carries the adjustment room (P6-F010-F1): a header a
        // Core node with the largest allowed adjustment accepts is
        // never refused.
        let cap = wall + MAX_FUTURE_BLOCK_TIME + DEFAULT_MAX_TIME_ADJUSTMENT;

        // Exactly at the cap: accepted (Core compares with a strict `>`).
        let hdr = header_with_time(cap as u32, bits);
        let ctx = ctx_for(&params, &w, tip);
        assert_eq!(
            engine.verify_sync(&ZeroHasher, &hdr, &ctx).unwrap(),
            HeaderClass::TipWindow
        );

        // One second past the cap: refused.
        let hdr = header_with_time((cap + 1) as u32, bits);
        assert!(matches!(
            engine.verify_sync(&ZeroHasher, &hdr, &ctx).unwrap_err(),
            PolicyError::TimeTooNew { height: h, time, max_allowed }
                if h == tip
                    && i64::from(time) == cap + 1
                    && max_allowed as i64 == cap
        ));

        // The card body's figure (2 h + 1 s — the Bitcoin-lineage cap):
        // Raptoreum's cap is 15 min (chain.h @ 458a069), so it is
        // refused all the more.
        let two_h = wall + 2 * 60 * 60 + 1;
        let hdr = header_with_time(two_h as u32, bits);
        assert!(matches!(
            engine.verify_sync(&ZeroHasher, &hdr, &ctx).unwrap_err(),
            PolicyError::TimeTooNew { height: h, time, .. }
                if h == tip && i64::from(time) == two_h
        ));
    }

    #[test]
    fn time_too_new_scoped_to_tip_window_but_too_old_is_not() {
        let params = crate::params::MAINNET;
        let tip = 1_400_000u64;
        let engine = PolicyEngine::new(false);
        let wall = wall_time();
        let two_h_plus_1 = wall + 2 * 60 * 60 + 1;

        // Post-checkpoint and outside the tip window (→ Audit): a
        // far-future time is accepted at the gate — no time-too-new, and
        // the max hash oracle is never invoked (no synchronous PoW).
        let audit_h = tip - 1_000;
        let w_a = time_window(audit_h);
        let bits_a = next_work_required(&w_a, &PowParams::MAINNET).0;
        let hdr_a = header_with_time(two_h_plus_1 as u32, bits_a);
        let ctx_a = ctx_for(&params, &w_a, tip);
        assert_eq!(
            engine.verify_sync(&max_hasher(), &hdr_a, &ctx_a).unwrap(),
            HeaderClass::Audit
        );

        // time-too-old still applies outside the window: at the parent's
        // median the same far-below window is refused.
        let hdr_old = header_with_time((120 * (audit_h - 6)) as u32, bits_a);
        assert!(matches!(
            engine.verify_sync(&max_hasher(), &hdr_old, &ctx_a).unwrap_err(),
            PolicyError::TimeTooOld { height: h, .. } if h == audit_h
        ));
    }

    #[test]
    fn time_rules_run_in_core_order_before_pow() {
        let params = crate::params::MAINNET;
        let tip = 1_400_000u64;
        let w = time_window(tip);
        let bits = next_work_required(&w, &PowParams::MAINNET).0;
        let engine = PolicyEngine::new(false);
        let median = 120 * (tip - 6);
        let wall = wall_time();

        // (1) nBits precedes the time rules (Core's order: bad-diffbits
        // first): a bad-nBits, too-old header reports BadNBits.
        let hdr = header_with_time(median as u32, bits ^ 0x0100_0000);
        let ctx = ctx_for(&params, &w, tip);
        assert!(matches!(
            engine.verify_sync(&max_hasher(), &hdr, &ctx).unwrap_err(),
            PolicyError::BadNBits { .. }
        ));

        // (2) time-too-old precedes the GhostRider gate: the max hash
        // oracle (which would fail PoW) never gets to run.
        let hdr = header_with_time(median as u32, bits);
        assert!(matches!(
            engine.verify_sync(&max_hasher(), &hdr, &ctx).unwrap_err(),
            PolicyError::TimeTooOld { .. }
        ));

        // (3) time-too-new precedes the GhostRider gate, too (one second
        // past the cap — the adjustment room is part of it).
        let hdr = header_with_time(
            (wall + MAX_FUTURE_BLOCK_TIME + DEFAULT_MAX_TIME_ADJUSTMENT + 1) as u32,
            bits,
        );
        assert!(matches!(
            engine.verify_sync(&max_hasher(), &hdr, &ctx).unwrap_err(),
            PolicyError::TimeTooNew { .. }
        ));
    }

    #[test]
    fn batch_gate_reports_the_lowest_time_failure() {
        // Same wiring as the sequential gate, batch form: the lowest
        // failing height wins, with the same error the per-header gate
        // would have returned.
        let params = crate::params::MAINNET;
        let tip = 1_400_000u64;
        let wall = wall_time();

        struct Recorder(Mutex<Vec<(String, u64)>>);
        impl PeerBanHook for Recorder {
            fn ban(&self, peer: &str, height: u64) {
                self.0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((peer.to_string(), height));
            }
        }
        let ban = Arc::new(Recorder(Mutex::new(Vec::new())));
        let pool = AuditPool::with_threads(2, Arc::new(ZeroHasher)).unwrap();
        let policy = PowPolicy::new(PolicyEngine::new(false), pool, ban).unwrap();

        // Batch 1: the first header is at its parent's median
        // (time-too-old); the second is clean.
        let w0 = time_window(tip);
        let w1 = time_window(tip + 1);
        let bits0 = next_work_required(&w0, &PowParams::MAINNET).0;
        let bits1 = next_work_required(&w1, &PowParams::MAINNET).0;
        let hdr0 = header_with_time((120 * (tip - 6)) as u32, bits0);
        let hdr1 = header_with_time((120 * ((tip + 1) - 6) + 1) as u32, bits1);
        let items = vec![
            SyncBatchItem {
                header: &hdr0,
                ctx: ctx_for(&params, &w0, tip),
            },
            SyncBatchItem {
                header: &hdr1,
                ctx: ctx_for(&params, &w1, tip + 1),
            },
        ];
        assert!(matches!(
            policy.verify_batch_sync(&items).unwrap_err(),
            PolicyError::TimeTooOld { height: h, median: m, .. }
                if h == tip && m == 120 * (tip - 6)
        ));

        // Batch 2: the first header is clean; the second is far in the
        // future (time-too-new) — the higher failure is reported.
        let hdr0 = header_with_time((120 * (tip - 6) + 1) as u32, bits0);
        let hdr1 = header_with_time((wall + 2 * 60 * 60 + 1) as u32, bits1);
        let items = vec![
            SyncBatchItem {
                header: &hdr0,
                ctx: ctx_for(&params, &w0, tip),
            },
            SyncBatchItem {
                header: &hdr1,
                ctx: ctx_for(&params, &w1, tip + 1),
            },
        ];
        assert!(matches!(
            policy.verify_batch_sync(&items).unwrap_err(),
            PolicyError::TimeTooNew { height: h, time, .. }
                if h == tip + 1 && i64::from(time) == wall + 2 * 60 * 60 + 1
        ));
    }

    #[test]
    fn genesis_header_skips_time_too_old() {
        // No parent (empty window): Core runs the contextual time
        // check only against a `pindexPrev`, so the genesis header is
        // gated on nBits + class alone.
        let params = crate::params::MAINNET;
        let engine = PolicyEngine::new(false);
        let bits = next_work_required(&[], &PowParams::MAINNET).0;
        let hdr = header_with_time(0, bits);
        let ctx = ctx_for(&params, &[], 0);
        assert_eq!(
            engine.verify_sync(&ZeroHasher, &hdr, &ctx).unwrap(),
            HeaderClass::PreCheckpoint
        );
    }
}
