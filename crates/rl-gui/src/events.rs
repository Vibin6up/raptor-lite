//! Event coalescing (PLAN §4.5/§7.4, P5-A1-1): the `Core` event stream,
//! throttled onto the Slint thread.
//!
//! `Sync`, `BalanceChanged`, `Tip` and `PeersChanged` collapse to their
//! latest value; `Warning` and `TxChanged` queue in order and are NEVER
//! collapsed. Flashes to the Slint thread happen at most 10 times a second
//! (`FLUSH_INTERVAL`, PLAN §4.5 "throttled to ≤ 10 updates/s per stream").
//! A receiver that fell behind its broadcast channel (`Lagged` — missed
//! events) re-reads `snapshot()` through the pump's `on_lag` hook: the
//! snapshot is the source of truth for everything coalescible, so one
//! re-read repairs the gap.
//!
//! `spawn_pump` runs the recv loop on its own plain thread with a small
//! current-thread tokio runtime — the same shape as `LiveDriver`'s per-call
//! runtimes: `spv_*` never runs inside it, and nothing on it blocks the UI
//! thread (`deliver` posts through `slint::invoke_from_event_loop`).

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::thread::JoinHandle;
use std::time::Duration;

use rl_core::BlockHash;
use rl_core::api::{Balances, CoreWarning, Event, PeerSummary, Snapshot, SyncProgress, TxSummary};
use tokio::runtime::Builder;
use tokio::sync::broadcast;

/// The flush cadence: 100 ms → at most 10 flushes/s (PLAN §4.5).
pub const FLUSH_INTERVAL: Duration = Duration::from_millis(100);

/// What one flush delivers to the Slint thread.
///
/// The coalesced kinds carry their LATEST value since the previous flush
/// (`None` when none arrived); the ordered kinds carry every item queued
/// since then, in arrival order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UiFlush {
    /// The latest `Sync(SyncProgress)` seen since the previous flush.
    pub sync: Option<SyncProgress>,
    /// The latest `BalanceChanged(Balances)` seen since the previous flush.
    pub balances: Option<Balances>,
    /// The latest `Tip` seen since the previous flush.
    pub tip: Option<TipInfo>,
    /// The latest `PeersChanged(PeerSummary)` seen since the previous flush.
    pub peers: Option<PeerSummary>,
    /// Every `Warning` since the previous flush, in order — never collapsed.
    pub warnings: Vec<CoreWarning>,
    /// Every `TxChanged(TxSummary)` since the previous flush, in order —
    /// never collapsed.
    pub txs: Vec<TxSummary>,
}

impl UiFlush {
    /// Nothing at all in this flush (the pump never delivers these).
    pub fn is_empty(&self) -> bool {
        self.sync.is_none()
            && self.balances.is_none()
            && self.tip.is_none()
            && self.peers.is_none()
            && self.warnings.is_empty()
            && self.txs.is_empty()
    }
}

/// The latest `Tip` seen since the previous flush.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TipInfo {
    /// The new height.
    pub height: u32,
    /// The new block hash.
    pub hash: BlockHash,
    /// Whether this tip carries a verified ChainLock.
    pub chainlocked: bool,
}

/// The coalescer: [`Self::feed`] an event, [`Self::flush`] the pending state
/// at most 10×/s. The first flush is immediate (no reason to delay the first
/// update a full interval); every later one waits out [`FLUSH_INTERVAL`].
#[derive(Default)]
pub struct EventCoalescer {
    last_flush: Option<std::time::Instant>,
    sync: Option<SyncProgress>,
    balances: Option<Balances>,
    tip: Option<TipInfo>,
    peers: Option<PeerSummary>,
    warnings: VecDeque<CoreWarning>,
    txs: VecDeque<TxSummary>,
}

impl EventCoalescer {
    /// An empty coalescer (nothing pending, no flush yet — the first flush
    /// will be immediate).
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one event: coalesce the latest-value kinds, queue the ordered
    /// kinds.
    pub fn feed(&mut self, event: Event) {
        match event {
            Event::Sync(s) => self.sync = Some(s),
            Event::BalanceChanged(b) => self.balances = Some(b),
            Event::Tip {
                height,
                hash,
                chainlocked,
                // `TipInfo` keeps the GUI's shape — pattern update only
                // (P5-FX-028a-F1; the flag stays on the event).
                agreed: _,
            } => {
                self.tip = Some(TipInfo {
                    height,
                    hash,
                    chainlocked,
                })
            }
            Event::PeersChanged(p) => self.peers = Some(p),
            Event::Warning(w) => self.warnings.push_back(w),
            Event::TxChanged(t) => self.txs.push_back(t),
            // P6-V24a / P6-V26: the Tools card polls `consolidation_status`
            // on its own tick (the event only says "something moved").
            Event::Consolidation(_) => {}
        }
    }

    /// The pending state, or `None` when nothing is pending or the
    /// [`FLUSH_INTERVAL`] has not elapsed since the last flush.
    pub fn flush(&mut self) -> Option<UiFlush> {
        self.flush_at(std::time::Instant::now())
    }

    /// The same decision as [`Self::flush`], but against an explicit
    /// "now" instead of the wall clock. Unit tests drive the cadence with
    /// this so they never sleep; production always goes through
    /// [`Self::flush`], so behaviour is unchanged.
    fn flush_at(&mut self, now: std::time::Instant) -> Option<UiFlush> {
        let due = match self.last_flush {
            Some(t) => now.duration_since(t) >= FLUSH_INTERVAL,
            None => true,
        };
        if !due {
            return None;
        }
        let out = UiFlush {
            sync: self.sync.take(),
            balances: self.balances.take(),
            tip: self.tip.take(),
            peers: self.peers.take(),
            warnings: self.warnings.drain(..).collect(),
            txs: self.txs.drain(..).collect(),
        };
        if out.is_empty() {
            return None;
        }
        self.last_flush = Some(now);
        Some(out)
    }
}

/// The lag-recovery shape: a re-read [`Snapshot`] becomes the flush a lagged
/// receiver would otherwise have missed (everything coalescible; the ordered
/// kinds are re-derived by the caller from history if it needs them).
pub fn snapshot_to_flush(snap: Snapshot) -> UiFlush {
    UiFlush {
        sync: Some(snap.sync),
        balances: Some(snap.balances),
        tip: Some(TipInfo {
            height: snap.tip_height,
            hash: snap.tip_hash,
            chainlocked: snap.tip_chainlocked,
        }),
        peers: Some(snap.peers),
        warnings: Vec::new(),
        txs: Vec::new(),
    }
}

/// Run the event pump on its own plain thread ("event-pump"): poll the
/// broadcast receiver with a [`FLUSH_INTERVAL`] tick and hand every flush to
/// `deliver` (wrap it in `slint::invoke_from_event_loop` so it lands on the
/// Slint thread).
///
/// `on_lag` fires when the receiver fell behind its channel (missed events —
/// `Lagged`); the production wiring re-reads `snapshot()` there (and posts
/// it through [`snapshot_to_flush`]). When the sender side drops (`Closed`)
/// the pump drains whatever is pending and exits.
///
/// Returns the thread handle (tests join it; the app keeps it alive until
/// close).
pub fn spawn_pump(
    rx: broadcast::Receiver<Event>,
    on_lag: impl Fn() + Send + 'static,
    mut deliver: impl FnMut(UiFlush) + Send + 'static,
) -> Result<JoinHandle<()>, String> {
    let handle = std::thread::Builder::new()
        .name("event-pump".into())
        .spawn(move || {
            let outcome = match Builder::new_current_thread().enable_all().build() {
                Ok(rt) => catch_unwind(AssertUnwindSafe(|| {
                    rt.block_on(pump(rx, &on_lag, &mut deliver))
                })),
                Err(e) => {
                    // A current-thread runtime build fails only when the OS
                    // refuses threads — the pump cannot run; the app's
                    // remaining plumbing (driver, CoreHandle) still works.
                    tracing::error!("event pump: cannot build the pump runtime: {e}");
                    Ok(())
                }
            };
            if let Err(payload) = outcome {
                tracing::error!(
                    "event pump: the pump thread panicked: {}",
                    panic_message(&payload)
                );
            }
        });
    handle.map_err(|e| format!("failed to spawn the event-pump thread: {e}"))
}

/// The pump loop: an event feeds the coalescer; a `Lagged` fires `on_lag`;
/// the [`FLUSH_INTERVAL`] tick (and the sender dropping) flush what is due.
async fn pump(
    mut rx: broadcast::Receiver<Event>,
    on_lag: &dyn Fn(),
    deliver: &mut dyn FnMut(UiFlush),
) {
    let mut coalescer = EventCoalescer::new();
    loop {
        match tokio::time::timeout(FLUSH_INTERVAL, rx.recv()).await {
            Ok(Ok(event)) => coalescer.feed(event),
            Ok(Err(broadcast::error::RecvError::Lagged(n))) => {
                tracing::warn!("event pump: lagged by {n} events; re-reading the snapshot");
                on_lag();
            }
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                if let Some(batch) = coalescer.flush() {
                    deliver(batch);
                }
                return;
            }
            // The tick: no events for a full interval — flush whatever is
            // pending (the coalescer enforces the 10/s cadence itself).
            Err(_) => {}
        }
        if let Some(batch) = coalescer.flush() {
            deliver(batch);
        }
    }
}

/// The panic payload as a user-safe message (the `core_handle` twin).
fn panic_message(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else {
        "panicked (no message)".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_core::api::CoreWarning;

    /// Deterministic coalescer shape: the first flush is immediate, the
    /// latest value wins, Warnings queue in order, and the 100 ms cadence
    /// blocks a second flush before it is due. Every flush is driven with
    /// an explicit instant (`flush_at`) — no wall clock, no sleep.
    #[test]
    fn coalescer_latest_and_ordered() {
        let t0 = std::time::Instant::now();
        let mut c = EventCoalescer::new();
        // Nothing fed → nothing to flush.
        assert!(c.flush_at(t0).is_none());

        c.feed(Event::Tip {
            height: 10,
            hash: BlockHash::ZERO,
            chainlocked: false,
            agreed: true,
        });
        c.feed(Event::Warning(CoreWarning::Message("first".into())));
        c.feed(Event::Tip {
            height: 12,
            hash: BlockHash::ZERO,
            chainlocked: true,
            agreed: true,
        });
        c.feed(Event::Warning(CoreWarning::Message("second".into())));

        let f = c.flush_at(t0).expect("first flush is immediate");
        assert_eq!(f.tip.map(|t| t.height), Some(12), "latest tip wins");
        assert!(f.tip.unwrap().chainlocked);
        assert_eq!(f.warnings.len(), 2);
        assert!(!f.is_empty());

        // Still pending after the flush? No — the flush drained everything.
        // 1 ms later is still inside the interval, and nothing is pending.
        assert!(
            c.flush_at(t0 + Duration::from_millis(1)).is_none(),
            "nothing left pending"
        );

        // Cadence: a new event right after a flush is NOT flushed again
        // before FLUSH_INTERVAL.
        c.feed(Event::Tip {
            height: 13,
            hash: BlockHash::ZERO,
            chainlocked: false,
            agreed: true,
        });
        assert!(
            c.flush_at(t0 + Duration::from_millis(1)).is_none(),
            "the cadence blocks a second flush within {FLUSH_INTERVAL:?}"
        );
    }

    /// Waiting out the interval makes the pending state flushable again.
    /// Driven with explicit instants (`flush_at`) — no wall clock, no sleep:
    /// the first flush is at `t0`, `t0 + 1 ms` is not yet due, and
    /// `t0 + FLUSH_INTERVAL` is due.
    #[test]
    fn coalescer_flushes_after_the_interval() {
        let t0 = std::time::Instant::now();
        let mut c = EventCoalescer::new();
        c.feed(Event::Warning(CoreWarning::LowPeers(1)));
        assert!(c.flush_at(t0).is_some(), "first flush is immediate");
        c.feed(Event::Warning(CoreWarning::LowPeers(2)));
        assert!(
            c.flush_at(t0 + Duration::from_millis(1)).is_none(),
            "not yet due"
        );
        let f = c
            .flush_at(t0 + FLUSH_INTERVAL)
            .expect("due after the interval");
        assert_eq!(f.warnings.len(), 1);
    }

    /// `snapshot_to_flush` maps a re-read snapshot onto the coalescible
    /// fields (the lag-recovery shape).
    #[test]
    fn snapshot_maps_to_a_flush() {
        let snap = rl_core::api::Snapshot {
            balances: rl_core::api::Balances {
                confirmed_sats: 7,
                unconfirmed_sats: 0,
                future_locked_sats: 0,
                maturing_sats: 0,
            },
            sync: rl_core::api::SyncProgress {
                phase: rl_core::api::SyncPhase::SteadyState,
                height: 42,
                target_height: 42,
                peers: 3,
                eta_secs: None,
                last_error: None,
                next_retry_secs: None,
                uncovered_below: None,
            },
            tip_height: 42,
            tip_hash: BlockHash::ZERO,
            tip_chainlocked: true,
            peers: rl_core::api::PeerSummary {
                connected: 3,
                limit: 8,
                distinct_subnets: 2,
            },
        };
        let f = snapshot_to_flush(snap);
        assert_eq!(
            f.tip,
            Some(TipInfo {
                height: 42,
                hash: BlockHash::ZERO,
                chainlocked: true
            })
        );
        assert_eq!(f.sync.unwrap().height, 42);
        assert!(f.warnings.is_empty() && f.txs.is_empty());
    }
}
