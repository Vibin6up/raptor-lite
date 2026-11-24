//! The broadcast event stream and the cached [`Snapshot`] behind
//! `Core::subscribe` / `Core::snapshot` (api.rs rows 492/497, PLAN §4.7).
//!
//! One [`EventBus`] per running `Core`: the runtime emits through it
//! (`Event::Sync`, `Tip`, `TxChanged`, `BalanceChanged`, `PeersChanged`,
//! `Warning`) and the API reads both ends. Every emitted event first
//! updates the cached snapshot, then lands on the broadcast channel — so
//! `Core::snapshot` is a pure cache read: no DB or peer I/O on the call
//! (row 497), and a subscriber that has seen an event can always read the
//! matching state back.

use std::sync::{Mutex, MutexGuard};

use rl_primitives::block::BlockHash;
use tokio::sync::broadcast;

use crate::api::{Balances, Event, PeerSummary, Snapshot, SyncPhase, SyncProgress};

/// The all-idle snapshot: what `Core::start` publishes as its first
/// `Event::Sync` (PLAN §5.2 "render cached balances immediately") and what
/// `Core::snapshot` returns before a runtime exists.
pub(crate) fn initial_snapshot() -> Snapshot {
    Snapshot {
        balances: Balances::default(),
        sync: SyncProgress {
            phase: SyncPhase::Idle,
            height: 0,
            target_height: 0,
            peers: 0,
            eta_secs: None,
            last_error: None,
            next_retry_secs: None,
            uncovered_below: None,
        },
        tip_height: 0,
        tip_hash: BlockHash::ZERO,
        tip_chainlocked: false,
        peers: PeerSummary {
            connected: 0,
            limit: 0,
            distinct_subnets: 0,
        },
    }
}

/// A dead `Event` receiver for a `Core` that has never been started: a
/// channel whose sender is dropped, so `recv()` yields `Empty` forever.
/// `Core::subscribe`'s frozen signature has no error path, so this is the
/// typed fallback instead of a panic.
pub(crate) fn dead_receiver() -> broadcast::Receiver<Event> {
    let (tx, rx) = broadcast::channel(1);
    drop(tx);
    rx
}

/// The shared event stream + cached snapshot (one per running `Core`).
///
/// The runtime holds an `Arc` to it (attached by
/// [`crate::spv::SpvRuntime::with_bus`]; standalone test runtimes keep
/// emitting through the plain sender passed at construction). All methods
/// take `&self` — `emit` may run outside the process slot (the
/// rebroadcast warning in `spv_rebroadcast_if_due` awaits past it), so
/// the cache carries its own lock. Public so integration tests can
/// drive a runtime against their own bus (the same pattern as
/// [`crate::spv::SpvSide`]).
pub struct EventBus {
    tx: broadcast::Sender<Event>,
    snap: Mutex<Snapshot>,
}

impl EventBus {
    /// A bus over a fresh broadcast channel of `capacity` slots, holding
    /// the initial idle snapshot.
    pub fn new(capacity: usize) -> Self {
        let (tx, _rx) = broadcast::channel(capacity);
        Self {
            tx,
            snap: Mutex::new(initial_snapshot()),
        }
    }

    /// A receiver on the broadcast stream (row 492).
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }

    /// The cached snapshot (row 497): a clone of the last emitted state.
    /// No I/O — the runtime keeps the cache current in [`Self::emit`].
    pub fn snapshot(&self) -> Snapshot {
        self.lock_snap().clone()
    }

    /// Seed the cached tip height from persisted state, for processes
    /// that open a wallet without wiring the live side (read-only
    /// commands): no `Event::Tip` can arrive there, so `tip_height`
    /// would otherwise stay at zero while the ledger's maturity rule —
    /// which spends against the same persisted height — says otherwise.
    /// A later `Event::Tip` from a running sync replaces the seed, and
    /// the seed itself is max-only, so it can never move the cache
    /// backwards.
    pub fn seed_tip(&self, height: u32) {
        let mut s = self.lock_snap();
        s.tip_height = s.tip_height.max(height);
    }

    /// Update the cache, then broadcast `ev`. The cache update happens
    /// even when there is no listener (a broadcast send fails only then) —
    /// subscribers can always read the last state via [`Self::snapshot`].
    pub fn emit(&self, ev: Event) {
        self.apply(&ev);
        let _ = self.tx.send(ev);
    }

    /// The broadcast-side sender (cloned for standalone runtimes built
    /// before the bus is attached).
    pub(crate) fn sender(&self) -> broadcast::Sender<Event> {
        self.tx.clone()
    }

    /// Fold one event into the cached snapshot. `TxChanged` and `Warning`
    /// carry no snapshot field of their own.
    fn apply(&self, ev: &Event) {
        let mut s = self.lock_snap();
        match ev {
            Event::Sync(p) => s.sync = p.clone(),
            Event::Tip {
                height,
                hash,
                chainlocked,
                // The cache keeps height/hash/chainlock only — the
                // agreement flag rides the stream to the CLI's drain
                // (P5-FX-028a-F1).
                agreed: _,
            } => {
                s.tip_height = *height;
                s.tip_hash = *hash;
                s.tip_chainlocked = *chainlocked;
            }
            Event::BalanceChanged(b) => s.balances = *b,
            Event::PeersChanged(p) => s.peers = *p,
            // P6-V24a: a consolidation run's progress has no snapshot field;
            // `Core::consolidation_status` is its read-back.
            Event::TxChanged(_) | Event::Warning(_) | Event::Consolidation(_) => {}
        }
    }

    fn lock_snap(&self) -> MutexGuard<'_, Snapshot> {
        self.snap.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seed_tip_feeds_the_cached_snapshot() {
        let bus = EventBus::new(4);
        assert_eq!(bus.snapshot().tip_height, 0);
        bus.seed_tip(203);
        assert_eq!(bus.snapshot().tip_height, 203);
        // A later Tip event replaces the seed…
        bus.emit(Event::Tip {
            height: 204,
            hash: BlockHash::ZERO,
            chainlocked: true,
            agreed: true,
        });
        assert_eq!(bus.snapshot().tip_height, 204);
        // …and the seed never moves the cache backwards.
        bus.seed_tip(200);
        assert_eq!(bus.snapshot().tip_height, 204);
    }
}
