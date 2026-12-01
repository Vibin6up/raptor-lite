//! Background PoW verification pool — "audit mode" (PLAN §5.5, ADR-0002;
//! card P2-A4).
//!
//! Every post-checkpoint header outside the tip window is fully
//! GhostRider-verified here in the background — **all** of them, newest
//! first, no sampling (ADR-0002's `SAMPLE = 1/32` stays as the documented
//! restore-pass optimization, dormant until its re-measure clause
//! triggers).
//!
//! The pool is a dedicated rayon thread pool sized
//! [`pool_size`](`max(1, cores − 2)`): two cores stay reserved for the
//! synchronous path and the audit pool never contends with it — that is
//! PLAN §5.5's "low priority". It stays off the sync path by timing, not by
//! a size cap: the pool receives no items until the tip window has passed
//! its synchronous gate (P4-G-F3), so it idles while the gate hashes — the
//! F3 8-thread cap is withdrawn (P4-G-F5 / ADR-0002). Batches are
//! cancellable: a reorg/fork-drop cancels pending work for the orphaned
//! height range ([`AuditPool::drop_range`]), and a result from a cancelled
//! batch is never accepted (no zombie results).
//!
//! Each [`AuditItem`] carries the peer that served the header: on a
//! failed verification, [`crate::pow::verify::PowPolicy`] fires that peer's ban
//! hook (the P2-A1 seam — this crate only depends on the trait).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use rayon::ThreadPoolBuilder;

use super::verify::{PowHasher, pow_within_target};

/// Thread-count formula: `max(1, cores − 2)` (PLAN §5.5 — two cores reserved
/// for the synchronous path; no cap). The F3 8-thread cap is withdrawn
/// (P4-G-F5 / ADR-0002): gr_bench showed +80 % from 8 to 16 threads, and the
/// audits start only after the tip-window gate, so a size cap isn't needed.
pub fn pool_size(cores: usize) -> usize {
    cores.saturating_sub(2).max(1)
}

/// Thread count for the **dedicated** tip-window gate pool
/// (`verify_batch_sync`'s parallel PoW pass), see [`tip_threads_for`].
pub fn tip_window_threads() -> usize {
    tip_threads_for(std::thread::available_parallelism().map_or(1, |n| n.get()))
}

/// P7-S6: half of the processor's threads (its cores, as a rule), at least
/// four and at most eight, never more than it has. A first sync waits for
/// this pool, and the wallet stays light: never all of a bigger processor
/// (ADR-0002).
pub fn tip_threads_for(threads: usize) -> usize {
    (threads / 2).clamp(4, 8).min(threads.max(1))
}

/// A header queued for background verification.
#[derive(Debug, Clone)]
pub struct AuditItem {
    /// Header height (the batch verifies newest-first regardless of input
    /// order).
    pub height: u64,
    /// Serialized 80-byte header (wire order) — the GhostRider preimage.
    pub header: [u8; 80],
    /// Compact target (nBits) the header was mined against.
    pub bits: u32,
    /// Peer that served this header — banned when verification fails
    /// (PLAN §5.5).
    pub peer: String,
}

/// Per-header outcome inside an audited batch.
#[derive(Debug, Clone)]
pub struct AuditedItem {
    /// The item that was verified.
    pub item: AuditItem,
    /// PoW outcome for that item.
    pub result: ItemResult,
}

/// Outcome of one header's GhostRider PoW.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemResult {
    /// `GhostRider(header) <= target(nBits)` — the header is honestly mined.
    Ok,
    /// PoW failed: the peer is banned and the branch dropped (the caller's
    /// job).
    BadPoW,
}

/// Outcome of one audited batch; verification inside ran newest-first.
#[derive(Debug, Clone)]
pub struct BatchOutcome {
    /// Batch id (as passed to [`AuditPool::audit`]).
    pub id: u64,
    /// Per-header results, newest first.
    pub items: Vec<AuditedItem>,
}

/// The pool could not be built (rayon refused to create its threads — an
/// environmental failure, not header data).
#[derive(Debug, thiserror::Error)]
#[error("failed to build the audit rayon pool: {0}")]
pub struct PoolBuildError(pub String);

struct LiveBatch {
    /// Inclusive height span covered by this batch (for
    /// [`AuditPool::drop_range`] overlap).
    lo: u64,
    hi: u64,
    /// Exact heights held by this batch (for [`AuditPool::live_items`] —
    /// the drain's unfinished count, P3-H2 — and [`AuditPool::live_heights`]:
    /// the driver's stale-audit requeue skips heights the pool still holds,
    /// P3-H3-F1).
    heights: BTreeSet<u64>,
    /// Set by [`AuditPool::drop_range`]; the running job stops at the next
    /// item boundary and never publishes a result.
    cancel: AtomicBool,
}

struct Inner {
    /// Live batches: id → state.
    live: BTreeMap<u64, Arc<LiveBatch>>,
    /// Settled batch ids (idempotent re-enqueue guard). A cancelled batch
    /// is *not* settled, so its id may be reused by the resync.
    settled: BTreeMap<u64, ()>,
    /// Completed (uncancelled) outcomes, completion order.
    completed: Vec<BatchOutcome>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Dedicated background verification pool (see module docs).
pub struct AuditPool {
    pool: rayon::ThreadPool,
    hasher: Arc<dyn PowHasher>,
    state: Arc<Mutex<Inner>>,
    idle: Arc<Condvar>,
}

impl AuditPool {
    /// Build a pool with exactly `threads` threads (minimum 1).
    pub fn with_threads(
        threads: usize,
        hasher: Arc<dyn PowHasher>,
    ) -> Result<Self, PoolBuildError> {
        let pool = ThreadPoolBuilder::new()
            .num_threads(threads.max(1))
            .build()
            .map_err(|e| PoolBuildError(e.to_string()))?;
        Ok(Self {
            pool,
            hasher,
            state: Arc::new(Mutex::new(Inner {
                live: BTreeMap::new(),
                settled: BTreeMap::new(),
                completed: Vec::new(),
            })),
            idle: Arc::new(Condvar::new()),
        })
    }

    /// A pool sized [`pool_size`] for this machine's parallelism.
    pub fn default(hasher: Arc<dyn PowHasher>) -> Result<Self, PoolBuildError> {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        Self::with_threads(pool_size(cores), hasher)
    }

    /// The hasher this pool runs verifications with, so a
    /// [`crate::pow::verify::PowPolicy`] facade can share one hasher between the
    /// synchronous gate and the background pass.
    pub fn hasher(&self) -> &dyn PowHasher {
        self.hasher.as_ref()
    }

    /// The first batch id [`AuditPool::audit`] would accept: one past the
    /// highest id submitted so far (live or settled). Callers that run
    /// repeatedly against one pool (the sync driver's passes) must start
    /// each sequence here — a reused id is dropped by the idempotent
    /// re-enqueue guard, silently.
    pub fn next_audit_id(&self) -> u64 {
        let inner = lock(&self.state);
        inner
            .settled
            .keys()
            .chain(inner.live.keys())
            .max()
            .map(|m| m + 1)
            .unwrap_or(0)
    }

    /// Enqueue a batch of headers for background verification (verified
    /// newest-first). A duplicate id (live or settled) is ignored. An
    /// empty batch settles immediately with no outcome.
    ///
    /// Returns `true` if the batch was enqueued (or settled empty).
    pub fn audit(&self, id: u64, items: Vec<AuditItem>) -> bool {
        let mut inner = lock(&self.state);
        if inner.live.contains_key(&id) || inner.settled.contains_key(&id) {
            return false;
        }
        if items.is_empty() {
            inner.settled.insert(id, ());
            return true;
        }
        let mut lo = u64::MAX;
        let mut hi = 0u64;
        let mut heights: BTreeSet<u64> = BTreeSet::new();
        for it in &items {
            lo = lo.min(it.height);
            hi = hi.max(it.height);
            heights.insert(it.height);
        }
        inner.live.insert(
            id,
            Arc::new(LiveBatch {
                lo,
                hi,
                heights,
                cancel: AtomicBool::new(false),
            }),
        );
        drop(inner);

        let state = self.state.clone();
        let idle = self.idle.clone();
        let hasher = self.hasher.clone();
        let live = inner_live_id(&self.state, id);
        self.pool.spawn(move || {
            let mut sorted = items;
            sorted.sort_by_key(|it| std::cmp::Reverse(it.height));
            let mut results = Vec::with_capacity(sorted.len());
            for it in sorted {
                if live.cancel.load(Ordering::Acquire) {
                    break; // fork drop: stop at the next item boundary
                }
                let h = hasher.pow_hash(&it.header);
                let result = if pow_within_target(&h, it.bits) {
                    ItemResult::Ok
                } else {
                    ItemResult::BadPoW
                };
                results.push(AuditedItem { item: it, result });
            }
            hasher.rest();
            let mut inner = lock(&state);
            if live.cancel.load(Ordering::Acquire) {
                // `drop_range` already removed us from `live`; the
                // results are never accepted.
            } else {
                inner.live.remove(&id);
                inner.settled.insert(id, ());
                inner.completed.push(BatchOutcome { id, items: results });
            }
            drop(inner);
            idle.notify_all();
        });
        true
    }

    /// Fork drop / reorg: cancel every live batch whose height span
    /// overlaps `[lo, hi]` (orphaned branches are abandoned — PLAN §5.5).
    /// A running job stops at its next item boundary; its results are
    /// never accepted. Returns the number of batches cancelled.
    pub fn drop_range(&self, lo: u64, hi: u64) -> usize {
        let mut inner = lock(&self.state);
        let doomed: Vec<u64> = inner
            .live
            .iter()
            .filter(|(_, b)| b.hi >= lo && b.lo <= hi)
            .map(|(id, _)| *id)
            .collect();
        let mut n = 0usize;
        for id in doomed {
            if let Some(b) = inner.live.remove(&id) {
                b.cancel.store(true, Ordering::Release);
                n += 1;
            }
        }
        n
    }

    /// Block until every live batch has settled (completed or
    /// cancelled). Returns `true` if the pool reached idle, `false` if
    /// `timeout` elapsed first (`None` waits indefinitely).
    pub fn wait_idle_timeout(&self, timeout: Option<Duration>) -> bool {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut guard = lock(&self.state);
        loop {
            if guard.live.is_empty() {
                return true;
            }
            match deadline {
                Some(dl) => {
                    // Chunked `wait_timeout` (version-robust): on the
                    // timeout arm the guard is re-acquired.
                    let remaining = dl.duration_since(Instant::now());
                    let chunk = remaining.min(Duration::from_millis(50));
                    guard = match self.idle.wait_timeout(guard, chunk) {
                        Ok((g, _)) => g,
                        Err(e) => PoisonError::into_inner(e).0,
                    };
                    if !guard.live.is_empty() && Instant::now() >= dl {
                        return false;
                    }
                }
                None => {
                    guard = self
                        .idle
                        .wait(guard)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            }
        }
    }

    /// Number of items still live in the pool (queued, not yet settled) —
    /// the audit drain's unfinished count (P3-H2).
    pub fn live_items(&self) -> usize {
        let inner = lock(&self.state);
        inner.live.values().map(|b| b.heights.len()).sum()
    }

    /// Lowest height among live items — `None` when the pool is idle
    /// (P3-H2).
    pub fn lowest_live_height(&self) -> Option<u64> {
        let inner = lock(&self.state);
        inner.live.values().map(|b| b.lo).min()
    }

    /// Every height still live in the pool (queued, not yet settled),
    /// sorted ascending (P3-H3-F1): the driver's stale-audit requeue
    /// (step 3b) skips these — the pool dedups by batch id only, so fresh
    /// ids for the same heights would audit them twice and stretch the
    /// drain deadline.
    pub fn live_heights(&self) -> Vec<u64> {
        let inner = lock(&self.state);
        let mut out: BTreeSet<u64> = BTreeSet::new();
        for batch in inner.live.values() {
            out.extend(batch.heights.iter().copied());
        }
        out.into_iter().collect()
    }

    /// Every completed (uncancelled) item in `lo..=hi` not yet taken by
    /// [`Self::drain_completed`], keyed by its exact preimage `(height,
    /// header, bits)` — pass or fail alike (P6-X66). The driver's
    /// stale-audit requeue (step 3b) skips a stored header whose identical
    /// bytes already carry a settled verdict: hashing them again repeats
    /// finished work. Read-only: the outcomes stay in place for the drain,
    /// which collects, bans and rolls back exactly as before.
    pub fn completed_items(&self, lo: u64, hi: u64) -> BTreeSet<(u64, [u8; 80], u32)> {
        let inner = lock(&self.state);
        inner
            .completed
            .iter()
            .flat_map(|batch| batch.items.iter())
            .filter(|it| (lo..=hi).contains(&it.item.height))
            .map(|it| (it.item.height, it.item.header, it.item.bits))
            .collect()
    }

    /// Take every completed (uncancelled) outcome, completion order.
    pub fn drain_completed(&self) -> Vec<BatchOutcome> {
        let mut inner = lock(&self.state);
        std::mem::take(&mut inner.completed)
    }
}

/// Fetch a live batch's state without holding the lock (panics free:
/// the id was just inserted above).
fn inner_live_id(state: &Mutex<Inner>, id: u64) -> Arc<LiveBatch> {
    let inner = lock(state);
    inner.live.get(&id).cloned().unwrap_or_else(|| {
        drop(inner);
        // Unreachable in practice (id was inserted microseconds ago and
        // `drop_range` cannot race a single-threaded caller mid-call);
        // fail closed with an empty span so nothing publishes.
        Arc::new(LiveBatch {
            lo: 0,
            hi: 0,
            heights: BTreeSet::new(),
            cancel: AtomicBool::new(true),
        })
    })
}
