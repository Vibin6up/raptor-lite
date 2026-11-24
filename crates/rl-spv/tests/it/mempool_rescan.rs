//! P4-A5 — the confirming rescan: a tx that reaches the peer AFTER our
//! initial mempool dump is still Seen within the same one-shot mempool
//! phase.
//!
//! Scripted peers, no node. Inbound peers share ONE Poisson trickle
//! clock in Core (net_processing.cpp, ~4500-4640): the initial `mempool`
//! dump AND later tx relays both fire at the next shared open (mean
//! 5 s). Pre-fix, the settle loop ended at the first quiet expiry (3 s)
//! — a tx arriving at the peer just after the dump was announced only at
//! the next shared open and missed by the round (Pending at 60 s /
//! 402 s; mined in the gap, straight to Confirmed). Now the first quiet
//! expiry fires one confirming `mempool` request — the peer's
//! `filterInventoryKnown` makes it a diff since the first dump — and the
//! drain settles on exactly ONE further quiet window. Both catch paths
//! are covered here: the trickle relay during the second window, and the
//! confirming dump when the relay misses.
//!
//! ```sh
//! cargo test -p rl-spv --test it mempool_rescan
//! ```

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rl_p2p::{Inv, InvType};
use rl_primitives::hash::Hash256;
use rl_primitives::tx::RawTx;

use rl_spv::bloom::BloomFilter;
use rl_spv::mempool::watch::{MempoolEvent, MempoolWatcher, TxConfirmState};
use rl_spv::scan::peer::{MempoolPeer, ScanMessage};
use rl_spv::scan::{PeerError, ScanPeer};

/// One deterministic test transaction (distinct `nlocktime` ⇒ distinct
/// txid).
fn make_tx(seed: u32) -> RawTx {
    RawTx {
        version: 3,
        tx_type: 0,
        inputs: Vec::new(),
        outputs: Vec::new(),
        nlocktime: seed,
        extra_payload: Vec::new(),
    }
}

fn inv(tx: &RawTx) -> Inv {
    Inv {
        inv_type: InvType::Tx,
        hash: tx.txid(),
    }
}

/// A scripted peer modelling Core's shared trickle clock.
///
/// - `request_mempool` #1 → the dump: `inv(tx1)` (a fresh connection
///   dumps immediately, `nNextInvSend = 0`).
/// - `tx2` "arrives at the peer" `tx2_arrives_at` after construction.
///   From then on it is either
///   - trickle-relayed: announced at the next message poll (the relay
///     path), or
///   - held back: re-sent by the CONFIRMING dump — `request_mempool` #2
///     (the rescan path).
///
/// Once announced or dumped it is never sent again (Core's
/// `filterInventoryKnown`).
/// - `request_txs` answers getdata with the full tx.
struct RescanPeer {
    queue: VecDeque<ScanMessage>,
    tx1: RawTx,
    tx2: RawTx,
    tx2_sent: bool,
    tx2_arrives_at: Duration,
    trickle_relay: bool,
    start: Instant,
    mempool_requests: Arc<AtomicUsize>,
}

impl RescanPeer {
    fn new(
        tx1: RawTx,
        tx2: RawTx,
        tx2_arrives_at: Duration,
        trickle_relay: bool,
        mempool_requests: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            queue: VecDeque::new(),
            tx1,
            tx2,
            tx2_sent: false,
            tx2_arrives_at,
            trickle_relay,
            start: Instant::now(),
            mempool_requests,
        }
    }

    /// Has `tx2` arrived at this peer yet?
    fn arrived(&self) -> bool {
        self.start.elapsed() >= self.tx2_arrives_at
    }

    /// The shared trickle open: announce `tx2` if it arrived and the
    /// relay path applies (once).
    fn maybe_trickle(&mut self) {
        if self.trickle_relay && self.arrived() && !self.tx2_sent {
            self.tx2_sent = true;
            self.queue.push_back(ScanMessage::Inv(vec![inv(&self.tx2)]));
        }
    }
}

impl ScanPeer for RescanPeer {
    fn load_filter(&mut self, _filter: &BloomFilter) -> Result<(), PeerError> {
        Ok(())
    }

    fn request_filtered_blocks(&mut self, _heights: &[u64]) -> Result<(), PeerError> {
        Ok(())
    }

    fn request_txs(&mut self, txids: &[Hash256]) -> Result<(), PeerError> {
        // Core answers getdata regardless of the filter bookkeeping.
        if txids.iter().any(|h| *h == self.tx1.txid()) {
            self.queue.push_back(ScanMessage::Tx(self.tx1.clone()));
        }
        if txids.iter().any(|h| *h == self.tx2.txid()) {
            self.queue.push_back(ScanMessage::Tx(self.tx2.clone()));
        }
        Ok(())
    }

    fn add_elements(&mut self, _items: &[Vec<u8>]) -> Result<(), PeerError> {
        Ok(())
    }

    fn next_message(&mut self) -> Option<ScanMessage> {
        self.maybe_trickle();
        self.queue.pop_front()
    }
}

impl MempoolPeer for RescanPeer {
    fn request_mempool(&mut self) -> Result<(), PeerError> {
        let n = self.mempool_requests.fetch_add(1, Ordering::SeqCst) + 1;
        if n == 1 {
            // The initial dump: everything the peer holds now.
            self.queue.push_back(ScanMessage::Inv(vec![inv(&self.tx1)]));
        } else if self.arrived() && !self.tx2_sent {
            // The confirming dump: a DIFF since the first one (Core's
            // filterInventoryKnown) — exactly the tx that arrived after
            // it.
            self.tx2_sent = true;
            self.queue.push_back(ScanMessage::Inv(vec![inv(&self.tx2)]));
        }
        Ok(())
    }

    fn request_invs(&mut self, _invs: &[Inv]) -> Result<(), PeerError> {
        Ok(())
    }
}

/// Fast windows for the test (production: 3 s quiet / 20 s cap / 100 ms
/// poll).
const QUIET: Duration = Duration::from_millis(200);
const CAP: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(20);

/// The regression: `tx2` reaches the peer after the initial dump and the
/// peer holds it for the CONFIRMING dump (no trickle relay in the window).
/// Pre-fix the drain ended at the first quiet expiry — `tx2` was never
/// requested, never Seen, and only `mempool` #1 was ever sent.
#[test]
fn confirming_rescan_catches_tx_arriving_after_the_dump() {
    let t1 = make_tx(1);
    let t2 = make_tx(2);
    let requests = Arc::new(AtomicUsize::new(0));
    // tx2 arrives well inside the round, but after dump #1.
    let peer = RescanPeer::new(
        t1.clone(),
        t2.clone(),
        Duration::from_millis(50),
        false,
        requests.clone(),
    );
    let mut watcher = MempoolWatcher::new(vec![peer], false);

    // The initial dump (what LiveNet::mempool does before the drain).
    watcher.request_mempool().expect("initial mempool request");
    let events = watcher
        .drain_until_settled(QUIET, CAP, POLL)
        .expect("drain settles");

    // Both txs Seen, in arrival order.
    let seen: Vec<Hash256> = events
        .iter()
        .filter_map(|e| match e {
            MempoolEvent::Seen { tx, .. } => Some(tx.txid()),
            _ => None,
        })
        .collect();
    assert!(
        seen.iter().position(|h| *h == t1.txid()).is_some_and(|i| {
            seen.iter()
                .position(|h| *h == t2.txid())
                .is_some_and(|j| i < j)
        }),
        "both txs must be Seen, t1 before t2 (events: {events:?})"
    );
    // THE regression assertion: the confirming request went out and the
    // delayed tx came back before the drain returned. Pre-fix:
    // requests == 1 and t2 absent.
    assert_eq!(
        requests.load(Ordering::SeqCst),
        2,
        "exactly one confirming rescan (not a rescan loop)"
    );
    assert_eq!(
        watcher.state(&t2.txid()),
        Some(TxConfirmState::Unverified),
        "the delayed tx is tracked (Seen from one peer = Unverified)"
    );
}

/// The other catch path: the peer TRICKLE-relays `tx2` during the second
/// quiet window (before the confirming dump fires). It must be Seen in
/// the same round.
#[test]
fn trickle_relay_in_the_second_window_is_seen_in_round() {
    let t1 = make_tx(3);
    let t2 = make_tx(4);
    let requests = Arc::new(AtomicUsize::new(0));
    let peer = RescanPeer::new(
        t1.clone(),
        t2.clone(),
        Duration::from_millis(100),
        true,
        requests.clone(),
    );
    let mut watcher = MempoolWatcher::new(vec![peer], false);

    watcher.request_mempool().expect("initial mempool request");
    let started = Instant::now();
    let events = watcher
        .drain_until_settled(QUIET, CAP, POLL)
        .expect("drain settles");
    let elapsed = started.elapsed();

    let seen: Vec<Hash256> = events
        .iter()
        .filter_map(|e| match e {
            MempoolEvent::Seen { tx, .. } => Some(tx.txid()),
            _ => None,
        })
        .collect();
    assert!(
        seen.iter().any(|h| *h == t2.txid()),
        "the relayed tx must be Seen (events: {events:?})"
    );
    // The relay fired at ~100 ms, inside the FIRST quiet window — the
    // drain's second window is what kept the round open long enough.
    // P6-V42 (finding 070 item 6): the bound is half the 5 s cap (a round
    // that runs to the cap takes all of it), not QUIET·3 + 100 ms, which a
    // loaded machine can overrun; the time is printed.
    eprintln!(
        "the round took {elapsed:?} (two quiet windows: {:?})",
        QUIET * 2
    );
    assert!(
        elapsed < CAP / 2,
        "the round ends at the second quiet expiry, not the cap (took {elapsed:?})"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 2);
}

/// Quiet round with nothing new: the confirming rescan runs exactly
/// once (empty diff) and the round settles at the second quiet expiry —
/// the rescan must not loop.
#[test]
fn empty_rescan_settles_without_looping() {
    let t1 = make_tx(5);
    let t2 = make_tx(6);
    let requests = Arc::new(AtomicUsize::new(0));
    // tx2 arrives long after the round — the confirming dump is empty.
    let peer = RescanPeer::new(
        t1.clone(),
        t2,
        Duration::from_secs(3600),
        false,
        requests.clone(),
    );
    let mut watcher = MempoolWatcher::new(vec![peer], false);

    watcher.request_mempool().expect("initial mempool request");
    let events = watcher
        .drain_until_settled(QUIET, CAP, POLL)
        .expect("drain settles");

    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, MempoolEvent::Seen { .. }))
            .count(),
        1,
        "only the initial-dump tx is Seen (events: {events:?})"
    );
    assert_eq!(
        requests.load(Ordering::SeqCst),
        2,
        "one confirming rescan, then settle"
    );
}
