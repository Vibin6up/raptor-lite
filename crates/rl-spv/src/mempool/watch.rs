//! The mempool watcher (P3-A5-2; PLAN §5.9).
//!
//! After a `filterload` the watcher sends `mempool` to each
//! [`MempoolPeer`] and then runs the live confirmation state machine the
//! spec describes:
//!
//! - a tx seen unconfirmed from one peer is [`TxConfirmState::Unverified`];
//!   a second peer relaying it, a verified lock or a block upgrades it;
//! - [`MempoolEvent`]s come out as things happen:
//!   [`MempoolEvent::Seen`] (a full tx arrived — with the cumulative peer
//!   set), [`MempoolEvent::Locked`] (a VERIFIED isdlock arrived — "Instant"),
//!   [`MempoolEvent::Gone`] (the tx left the mempool into a verified
//!   merkleblock);
//! - **live mode, same rule as ChainLocks**: "Instant" appears ONLY when a
//!   verified lock arrives. Nothing ever blocks waiting for one — the
//!   watcher is a pure message-state machine, so a lock that never comes
//!   simply never shows up;
//! - with spork 2 inactive ([`crate::sporks::is_active`]), InstantSend is
//!   off and nothing waits: lock invs are not even `getdata`'d, and a lock
//!   frame arriving is ignored rather than verified.
//!
//! An `inv` is only an announcement — every txid and lock hash it carries
//! is `getdata`'d (deduplicated per peer) and the payload verified before
//! it changes state (a lock by [`LockVerifier`], a block match by its PMT).
//! An unverified lock, whatever its source, never marks a tx Instant.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use rl_p2p::{Inv, InvType, IsLockPayload, IsdLock};
use rl_primitives::Decodable;
use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::Decoder;
use rl_primitives::hash::Hash256;
use rl_primitives::tx::{RawTx, Txid};
use thiserror::Error;

use crate::mempool::islock::{
    IsdLockCheck, IsdLockError, IsdLockPreVerifyError, preverify_isdlock,
};
use crate::scan::HeaderProvider;
use crate::scan::peer::{MempoolPeer, ScanMessage};
use crate::scan::scanner::decode_pmt;

/// One confirmation event the watcher emits (PLAN §5.9).
#[derive(Clone, Debug)]
pub enum MempoolEvent {
    /// A full tx arrived (the `getdata` answer to an announced inv).
    /// `peers` is the cumulative set of distinct peers that delivered this
    /// tx — one entry means it is still [`TxConfirmState::Unverified`],
    /// two or more mean the relay is independently confirmed (different
    /// /16s when the watcher has the peers' networks, F17's rest).
    Seen {
        /// The transaction as delivered.
        tx: RawTx,
        /// P6-X162: the tx's id, computed once on the wire bytes where
        /// they arrived (the peer's `TxWithId` message) — equals
        /// `tx.txid()` (the decoder consumes exactly those bytes and they
        /// are canonical), carried so booking and the ledger write never
        /// re-hash the transaction.
        txid: Txid,
        /// Peer indexes (into the watcher's peer set) that delivered it.
        peers: Vec<usize>,
        /// P6-V43 (finding 049): no second relay can count for this tx —
        /// every peer that shares the deliverer's watched items sits in the
        /// deliverer's /16, or there is none (the two-peer split gives each
        /// item to ONE peer). It stays `Unverified` until a block or a
        /// verified lock: "seen by one peer; waiting for a block". Set only
        /// on a first delivery, and only when the caller gave the split
        /// ([`MempoolWatcher::with_relay_partners`]).
        one_peer: bool,
    },
    /// A VERIFIED deterministic lock arrived for this tx: it is now
    /// "Instant" ([`TxConfirmState::Instant`]). Unverified locks never
    /// produce this event.
    Locked {
        /// The locked txid.
        txid: Hash256,
    },
    /// The tx left the mempool: a merkleblock PROVEN against one of our
    /// stored headers matched it, so it is mined
    /// ([`TxConfirmState::Mined`]).
    Gone {
        /// The mined txid.
        txid: Hash256,
        /// The height of the proven block (from our stored header).
        height: u64,
        /// The proven block hash (wire/internal byte order, AGENTS rule 7).
        block_hash: Hash256,
    },
}

/// How confirmed a tracked tx is (PLAN §5.9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxConfirmState {
    /// Seen unconfirmed from exactly one peer — any peer could be lying.
    Unverified,
    /// Two or more distinct peers in different /16 networks relayed it
    /// (PLAN §5.9; F17's rest, P4-A2-4) — the relay is confirmed, but it
    /// is not "Instant" (no verified lock).
    Verified,
    /// A verified isdlock covers it — "Instant".
    Instant,
    /// Included in a verified (PMT-checked) block. Terminal.
    Mined,
}

/// Verifies a deterministic lock against the chain. The production
/// implementation wraps [`crate::mempool::IsdLockChecker`] (P3-A5-1); the
/// trait keeps the watcher transport- and runtime-agnostic (the checker
/// is `async`, this state machine is driven by synchronous polls).
pub trait LockVerifier {
    /// Full §3.9 check: `cycle_height` is the height of the lock's
    /// `cycle_hash` in our chain, `tip` our current chain tip.
    fn verify(
        &self,
        isd: &rl_p2p::IsdLock,
        cycle_height: u64,
        tip: u64,
    ) -> Result<IsdLockCheck, IsdLockError>;

    /// `dkgInterval` of the network's InstantSend llmq — drives the
    /// cycle-boundary gate below.
    fn dkg_interval(&self) -> u32;
}

/// Errors the watcher surfaces. All are typed (AGENTS.md rule 5): the
/// caller decides peer-scoring and recovery.
#[derive(Debug, Error)]
pub enum MempoolError {
    /// A peer refused or dropped a request (`mempool`, `getdata`).
    #[error("peer {peer}: {reason}")]
    Peer {
        /// The failing peer index.
        peer: usize,
        /// The peer's own error text.
        reason: String,
    },
    /// The lock failed the structural preverify (Core bans the sender).
    #[error("isdlock preverify failed (peer {peer}): {source}")]
    BadLock {
        /// The sending peer index.
        peer: usize,
        /// The structural failure.
        #[source]
        source: IsdLockPreVerifyError,
    },
    /// The lock's `cycleHash` is not in our header chain — fetch headers
    /// first, then retry (the P3-A5-1 note's "header fetch first").
    #[error("isdlock cycle block {0} is not in our chain")]
    CycleBlockUnknown(Hash256),
    /// The cycle block's height is not a DKG interval boundary — Core
    /// `ProcessMessageInstantSendLock` misbehaviour gate
    /// (`height % dkgInterval != 0`).
    #[error(
        "isdlock cycle block height {height} is not a DKG interval boundary (% {interval}) — peer {peer} misbehaving"
    )]
    BadLockCycle {
        /// The cycle block height.
        height: u64,
        /// `dkgInterval`.
        interval: u32,
        /// The sending peer index.
        peer: usize,
    },
    /// No quorum in either pass verified the signature — an untrusted
    /// lock; the tx is NOT marked Instant (Core misbehaves the sender).
    #[error("isdlock rejected by every quorum (peer {peer}): txid {txid}")]
    LockRejected {
        /// The sending peer index.
        peer: usize,
        /// The lock's txid.
        txid: Hash256,
    },
    /// The SML quorum history fetch behind the verification failed.
    #[error("isdlock verification failed: {0}")]
    Verify(#[source] IsdLockError),
    /// InstantSend is on but no [`LockVerifier`] was attached.
    #[error("no lock verifier attached while instant send is on")]
    NoVerifier,
    /// The merkleblock header or PMT could not be decoded/checked.
    #[error("merkleblock undecodable: {0}")]
    BadMerkleBlock(String),
}

/// `cycleHash → height` resolution (the header lookup).
pub type CycleLookup = Box<dyn Fn(&Hash256) -> Option<u64>>;

/// `block hash → (height, stored merkle_root)` resolution: how a
/// merkleblock's header is proved against the chain we stored (P3-H1,
/// Fable F14).
pub type HeaderLookup = Box<dyn Fn(&Hash256) -> Option<(u64, Hash256)>>;

/// A tracked tx's state.
#[derive(Debug)]
struct Tracked {
    /// The confirmation state.
    state: TxConfirmState,
    /// Distinct peer indexes that delivered the full tx.
    peers: BTreeSet<usize>,
    /// A verified lock has been applied to this tx (dedupes re-delivered
    /// locks — the `Locked` event fires once, on the transition).
    locked: bool,
}

/// The mempool watcher over a set of mempool peers (PLAN §5.9).
///
/// Build it AFTER the peers' `filterload`; call [`Self::request_mempool`],
/// then loop [`Self::step`] (each call drains every peer's pending
/// messages and returns the events that happened).
pub struct MempoolWatcher<P: MempoolPeer> {
    /// The peers, in index order (event peer indexes refer to this).
    peers: Vec<P>,
    /// Whether spork 2 is active (A3's `is_active`) — the InstantSend
    /// gate. When `false`, locks are ignored and never requested.
    instant_send: bool,
    /// Our chain tip, for the isdlock sign-height rule.
    tip: u64,
    /// `cycleHash → height` resolution (the header lookup).
    cycle_lookup: Option<CycleLookup>,
    /// `block hash → (height, stored merkle_root)`: a merkleblock is
    /// trusted only when its header is here and its PMT root equals the
    /// stored merkle root (P3-H1, Fable F14).
    header_lookup: Option<HeaderLookup>,
    /// Merkleblocks whose header we stored but whose PMT root mismatched
    /// the stored merkle root (Fable F14's forged proof, rejected).
    forged_merkle_blocks: usize,
    /// Locks that failed verification — bad lock, unknown cycle, off-interval
    /// cycle, verify failure, rejected by every quorum — and were dropped
    /// (Core scores the sender and moves on; P4-A5-F1). The tx is left
    /// untouched and the mempool phase carries on.
    dropped_locks: usize,
    /// The lock verifier (needed only when `instant_send` is on).
    verifier: Option<Box<dyn LockVerifier>>,
    /// Tracked txids (unconfirmed + confirmed).
    tracked: HashMap<Hash256, Tracked>,
    /// txids the last merkleblocks matched (mined) — consumed by a
    /// follow-up delivery or read at state-query time.
    mined_at: HashMap<Hash256, Hash256>,
    /// Per peer: txids already `getdata`'d (dedupe re-announcements).
    want_tx: Vec<HashSet<Hash256>>,
    /// Per peer: lock hashes already `getdata`'d.
    want_lock: Vec<HashSet<Hash256>>,
    /// Per peer: the /16 network key of its endpoint (`sixteen_key` of
    /// the host: IPv4/IPv6 first two octets, a hostname its own network)
    /// — F17's rest (P4-A2-4). `None` when the caller gave no endpoints:
    /// the legacy rule (any two distinct peers) then applies, so a caller
    /// that KNOWS the endpoints must call
    /// [`Self::with_peer_networks`] or the /16 gate silently does not run.
    peer_networks: Option<Vec<u64>>,
    /// Per peer: the other peers holding any of its watched items in the
    /// mempool split (P6-V43, [`crate::bloom::policy::mempool_relay_partners`]).
    /// `None` when the caller gave no split: no `Seen` claims `one_peer`.
    relay_partners: Option<Vec<Vec<usize>>>,
}

impl<P: MempoolPeer> MempoolWatcher<P> {
    /// A new watcher over `peers`.
    ///
    /// `instant_send` mirrors spork 2 (A3's [`crate::sporks::is_active`]):
    /// `false` turns the whole lock path off — nothing is requested,
    /// nothing is verified, nothing waits.
    pub fn new(peers: Vec<P>, instant_send: bool) -> Self {
        let n = peers.len();
        Self {
            peers,
            instant_send,
            tip: 0,
            cycle_lookup: None,
            header_lookup: None,
            forged_merkle_blocks: 0,
            dropped_locks: 0,
            verifier: None,
            tracked: HashMap::new(),
            mined_at: HashMap::new(),
            want_tx: (0..n).map(|_| HashSet::new()).collect(),
            want_lock: (0..n).map(|_| HashSet::new()).collect(),
            peer_networks: None,
            relay_partners: None,
        }
    }

    /// Our current chain tip (used by the isdlock sign-height rule).
    pub fn set_tip(&mut self, tip: u64) {
        self.tip = tip;
    }

    /// How the lock's `cycleHash` resolves to a chain height (the header
    /// lookup; `None` → [`MempoolError::CycleBlockUnknown`]).
    pub fn with_cycle_lookup(&mut self, f: impl Fn(&Hash256) -> Option<u64> + 'static) {
        self.cycle_lookup = Some(Box::new(f));
    }

    /// How a merkleblock's header is proved against the chain we stored
    /// (P3-H1): `block hash → (height, stored merkle_root)`. Without it,
    /// no merkleblock can prove anything — every one is ignored (the next
    /// sync's scan still proves real blocks).
    pub fn with_header_lookup(&mut self, f: impl Fn(&Hash256) -> Option<(u64, Hash256)> + 'static) {
        self.header_lookup = Some(Box::new(f));
    }

    /// How many merkleblocks arrived with a header we stored but a PMT
    /// root that does not match its stored merkle root — Fable F14's
    /// forged proof, rejected and counted (the caller scores the peer).
    pub fn forged_merkle_blocks(&self) -> usize {
        self.forged_merkle_blocks
    }

    /// How many locks failed verification — a bad lock, an unknown cycle, an
    /// off-interval cycle, a verify failure, or one rejected by every quorum
    /// — and were dropped: logged, counted, the tx left untouched, and the
    /// mempool phase carried on (Core scores the sender and drops the lock;
    /// P4-A5-F1). The caller scores the peer from this count.
    pub fn dropped_locks(&self) -> usize {
        self.dropped_locks
    }

    /// The verifier for deterministic locks (required when InstantSend is
    /// on and a lock arrives).
    pub fn with_verifier(&mut self, v: Box<dyn LockVerifier>) {
        self.verifier = Some(v);
    }

    /// Give the watcher each peer's /16 network key, in peer-index order —
    /// F17's rest (P4-A2-4). With keys set, the second-relay upgrade to
    /// `Verified` fires only when the relaying peers sit in DIFFERENT /16s:
    /// two peers in one /16 are one observer (one operator, one datacenter)
    /// and cannot fake a second relay. Keys come from
    /// `rl_p2p::peer::manager::sixteen_key` on each endpoint's host (IPv4/
    /// IPv6: first two octets; a hostname is its own network). A peer whose
    /// index has no key has an UNKNOWN /16 and can never establish the
    /// diversity on its own.
    ///
    /// Without this call the legacy rule (any two distinct peers) applies —
    /// a caller that knows the endpoints MUST call it (the live mempool
    /// phase does, from the endpoints it dialed).
    pub fn with_peer_networks(&mut self, networks: Vec<u64>) {
        self.peer_networks = Some(networks);
    }

    /// Give the watcher the mempool split's relay partners, in peer-index
    /// order (P6-V43, finding 049): for each peer, the other peers holding
    /// any of the same watched items
    /// ([`crate::bloom::policy::mempool_relay_partners`] of the load the
    /// peers' filters came from). A first delivery from a peer none of whose
    /// partners could make a second relay count — none at all (the two-peer
    /// split) or all in its /16 under [`Self::with_peer_networks`] — is a
    /// `Seen` with `one_peer` set: the tx stays `Unverified` until a block.
    pub fn with_relay_partners(&mut self, partners: Vec<Vec<usize>>) {
        self.relay_partners = Some(partners);
    }

    /// P6-V43: is a delivery from `p` the only relay that can count? True
    /// when the caller gave the split and no partner of `p` would form a
    /// different-/16 pair with it (the same test as the upgrade's). Without
    /// the split nothing is claimed (`false`).
    fn one_peer_only(&self, p: usize) -> bool {
        let Some(partners) = self.relay_partners.as_ref().and_then(|v| v.get(p)) else {
            return false;
        };
        let nets = self.peer_networks.as_deref();
        !partners
            .iter()
            .any(|&q| q != p && Self::different_networks(nets, &[p, q].into_iter().collect()))
    }

    /// Whether any two of `delivered` sit in different /16 networks (F17
    /// rest, P4-A2-4). Without keys (`None`) the legacy rule applies —
    /// any two distinct peers suffice.
    fn different_networks(nets: Option<&[u64]>, delivered: &BTreeSet<usize>) -> bool {
        let Some(nets) = nets else {
            return true;
        };
        let mut first: Option<u64> = None;
        for &q in delivered {
            if let Some(net) = nets.get(q).copied() {
                match first {
                    None => first = Some(net),
                    Some(f) if f != net => return true,
                    Some(_) => {}
                }
            }
            // a peer without a key has an unknown /16 and proves nothing
        }
        false
    }

    /// Would a delivery from peer `p` upgrade `txid` to `Verified` under
    /// the /16 rule (F17 rest, P4-A2-4)? Computed BEFORE the `tracked`
    /// entry's mutable borrow, which would overlap this read. Only
    /// meaningful while the tx is `Unverified` and `p` has not delivered
    /// it yet; anything else never upgrades.
    fn upgrade_would_differ(&self, txid: &Hash256, p: usize) -> bool {
        let Some(t) = self.tracked.get(txid) else {
            return false; // first delivery: nothing to upgrade
        };
        if t.state != TxConfirmState::Unverified || t.peers.contains(&p) {
            return false;
        }
        let mut joined = t.peers.clone();
        joined.insert(p);
        Self::different_networks(self.peer_networks.as_deref(), &joined)
    }

    /// Send `mempool` to every live peer (PLAN §5.9: after `filterload`).
    pub fn request_mempool(&mut self) -> Result<(), MempoolError> {
        for (i, peer) in self.peers.iter_mut().enumerate() {
            if peer.dead() {
                continue;
            }
            peer.request_mempool().map_err(|e| MempoolError::Peer {
                peer: i,
                reason: e.to_string(),
            })?;
        }
        Ok(())
    }

    /// Extend every live peer's height index from `headers`, so blocks
    /// mined after the peers connected become requestable (a snapshot
    /// peer like [`crate::scan::TcpScanPeer`] otherwise can't resolve a
    /// new height). Peers whose transport can't extend (the trait
    /// default) fail the call — reconnect them instead.
    pub fn extend_heights(&mut self, headers: &dyn HeaderProvider) -> Result<(), MempoolError> {
        for (i, peer) in self.peers.iter_mut().enumerate() {
            if peer.dead() {
                continue;
            }
            peer.extend_heights(headers)
                .map_err(|e| MempoolError::Peer {
                    peer: i,
                    reason: e.to_string(),
                })?;
        }
        Ok(())
    }

    /// Request `MSG_FILTERED_BLOCK`s for these heights from every live
    /// peer — the block-match half of PLAN §5.9. The watcher never fetches
    /// blocks on its own: when a new tip lands the caller tells it, and the
    /// peers' merkleblocks then mark their PMT-matched txids mined.
    pub fn request_filtered_blocks(&mut self, heights: &[u64]) -> Result<(), MempoolError> {
        for (i, peer) in self.peers.iter_mut().enumerate() {
            if peer.dead() {
                continue;
            }
            peer.request_filtered_blocks(heights)
                .map_err(|e| MempoolError::Peer {
                    peer: i,
                    reason: e.to_string(),
                })?;
        }
        Ok(())
    }

    /// Poll every peer once, process what arrived, return the events.
    ///
    /// Deterministic per message: `inv`s are `getdata`'d (deduplicated per
    /// peer), delivered `tx`s move the state machine, lock frames are
    /// verified, and merkleblocks mark their PMT-matched txids mined.
    pub fn step(&mut self) -> Result<Vec<MempoolEvent>, MempoolError> {
        let mut events = Vec::new();
        for p in 0..self.peers.len() {
            // Drain this peer's pending messages before processing any
            // of them: `next_message` borrows the peer, and the
            // handlers borrow the whole watcher, so the two borrows
            // must not overlap.
            let drained: Vec<ScanMessage> = {
                let mut got = Vec::new();
                while let Some(m) = self.peers[p].next_message() {
                    got.push(m);
                }
                got
            };
            for msg in drained {
                match msg {
                    ScanMessage::Inv(invs) => self.on_inv(p, &invs)?,
                    ScanMessage::IsLock(lock) => self.on_lock(p, lock, &mut events)?,
                    ScanMessage::Tx(tx) => self.on_tx(p, tx, &mut events),
                    ScanMessage::TxWithId { tx, txid } => self.on_tx_id(p, tx, txid, &mut events),
                    ScanMessage::MerkleBlock(mb) => self.on_merkle_block(p, mb, &mut events)?,
                    // A getdata'd tx/lock the peer will not deliver —
                    // forget the request (a re-announce may retry it);
                    // no state change: absence proves nothing.
                    ScanMessage::NotFound(hash) => {
                        self.want_tx[p].remove(&hash);
                        self.want_lock[p].remove(&hash);
                    }
                }
            }
        }
        Ok(events)
    }

    /// Settle the mempool view: drain [`Self::step`] until nothing new has
    /// arrived for `quiet` AFTER the confirming rescan, or `cap` expires.
    /// `poll` is the gap between steps (the peers drain non-blocking, so it
    /// only bounds how late an event surfaces).
    ///
    /// **P4-A5 (root cause of late Pending):** inbound peers share ONE
    /// Poisson trickle clock in Core (`net_processing.cpp`, ~4500-4640 —
    /// the initial `mempool` dump AND later tx relays both fire at the
    /// next shared open, mean 5 s). A tx arriving at the peer just after
    /// the initial dump is thus announced only at the next shared open —
    /// typically AFTER a bare quiet window would have closed, so the
    /// one-shot mempool phase ended with the tx unseen (Pending at
    /// 60 s / 402 s; mined in the gap, straight to Confirmed).
    ///
    /// So the FIRST quiet expiry does not end the drain: it fires one
    /// confirming `mempool` request — the peer's `filterInventoryKnown`
    /// makes that dump a diff since the first one — and starts exactly
    /// ONE further quiet window. Only that second expiry, or the hard
    /// cap, ends the drain. This is a rescan, not a timeout bump: the
    /// quiet window itself stays `quiet`. A tx that the peer relays
    /// during that second window is caught by the trickle path; one the
    /// relay misses, the confirming dump catches; both paths land inside
    /// this call.
    pub fn drain_until_settled(
        &mut self,
        quiet: Duration,
        cap: Duration,
        poll: Duration,
    ) -> Result<Vec<MempoolEvent>, MempoolError> {
        let start = Instant::now();
        let mut last_event = start;
        let mut rescan_done = false;
        let mut events = Vec::new();
        loop {
            let ev = self.step()?;
            let now = Instant::now();
            if !ev.is_empty() {
                last_event = now;
                events.extend(ev);
            }
            let settled = now - last_event >= quiet;
            let capped = now - start >= cap;
            if !settled && !capped {
                std::thread::sleep(poll);
                continue;
            }
            if capped || rescan_done {
                break;
            }
            // First quiet expiry: the confirming rescan (a peer-side
            // diff since the initial dump), then one more quiet window.
            rescan_done = true;
            eprintln!(
                "mempool: quiet after {:.1}s — confirming rescan",
                start.elapsed().as_secs_f32()
            );
            self.request_mempool()?;
            last_event = now;
            std::thread::sleep(poll);
        }
        Ok(events)
    }

    /// The confirmation state of a tracked txid.
    pub fn state(&self, txid: &Hash256) -> Option<TxConfirmState> {
        // A merkleblock match beats everything, even if the delivery
        // bookkeeping has not caught up yet.
        if self.mined_at.contains_key(txid)
            || self
                .tracked
                .get(txid)
                .is_some_and(|t| t.state == TxConfirmState::Mined)
        {
            return Some(TxConfirmState::Mined);
        }
        self.tracked.get(txid).map(|t| t.state)
    }

    /// Peer indexes that delivered the full tx (empty for a tx known only
    /// from an inv).
    pub fn delivered_by(&self, txid: &Hash256) -> Vec<usize> {
        self.tracked
            .get(txid)
            .map(|t| t.peers.iter().copied().collect())
            .unwrap_or_default()
    }

    /// True when a VERIFIED lock marks this tx "Instant" (and it has not
    /// been mined yet — a mined tx is confirmed, the lock is history).
    pub fn is_instant(&self, txid: &Hash256) -> bool {
        self.tracked
            .get(txid)
            .is_some_and(|t| t.state == TxConfirmState::Instant)
    }

    /// `inv` batch from peer `p` (a mempool reply or a relay burst).
    /// Each entry is only an announcement: `getdata` it, deduplicated —
    /// a re-announce of a hash already requested from this peer is noise.
    fn on_inv(&mut self, p: usize, invs: &[Inv]) -> Result<(), MempoolError> {
        for inv in invs {
            // What this entry asks for, and whether this peer owes it
            // still (`insert` = first request from this peer).
            let (is_lock, fresh) = match inv.inv_type {
                InvType::Tx => (false, self.want_tx[p].insert(inv.hash)),
                // A lock announcement. Only fetched while InstantSend is
                // on — with spork 2 off there is nothing to wait for.
                InvType::IsdLock | InvType::IsLock if self.instant_send => {
                    (true, self.want_lock[p].insert(inv.hash))
                }
                // Blocks, clsigs, mnlistdiff, sporks …: other modules'
                // inventory. This watcher does not consume it.
                _ => continue,
            };
            if !fresh {
                continue;
            }
            if is_lock {
                // Typed getdata (MSG_ISDLOCK): Core answers a lock
                // request with the lock frame (net_processing.cpp:1859).
                self.peers[p]
                    .request_invs(std::slice::from_ref(inv))
                    .map_err(|e| MempoolError::Peer {
                        peer: p,
                        reason: e.to_string(),
                    })?;
            } else {
                self.peers[p]
                    .request_txs(&[inv.hash])
                    .map_err(|e| MempoolError::Peer {
                        peer: p,
                        reason: e.to_string(),
                    })?;
            }
        }
        Ok(())
    }

    /// A delivered full `tx` from peer `p`.
    fn on_tx(&mut self, p: usize, tx: RawTx, events: &mut Vec<MempoolEvent>) {
        // P6-X162: the id is computed here only for callers that carried
        // no id (test peers, cold paths); the wire path uses
        // [`Self::on_tx_id`] with the id hashed once on arrival.
        let txid = tx.txid();
        self.on_tx_id(p, tx, txid, events)
    }

    /// A delivered full tx whose id was computed once on its wire bytes
    /// ([`ScanMessage::TxWithId`] — P6-X162).
    fn on_tx_id(&mut self, p: usize, tx: RawTx, txid: Txid, events: &mut Vec<MempoolEvent>) {
        // The id travels BESIDE the tx, never cached inside it: in debug
        // builds prove it still belongs to this body (an id can never be
        // stale for a different body).
        debug_assert_eq!(txid, tx.txid(), "carried txid must match the body");
        // Delivered after its merkleblock (Core pushes matched txs
        // behind the block): it is mined, not a fresh mempool entry.
        if self.mined_at.remove(&txid).is_some() {
            if let Some(t) = self.tracked.get_mut(&txid)
                && t.state != TxConfirmState::Mined
            {
                t.state = TxConfirmState::Mined;
            }
            return;
        }
        // F17's rest (P4-A2-4): does this delivery establish a
        // different-/16 relay pair? Decided BEFORE the entry borrow below
        // (it reads `tracked` + `peer_networks`, which the mutable borrow
        // would overlap). Only matters when the tx is already
        // `Unverified` and `p` is a NEW deliverer.
        let would_differ = self.upgrade_would_differ(&txid, p);
        // P6-V43: read before the borrow as well; used by a first delivery.
        let one_peer = self.one_peer_only(p);
        match self.tracked.entry(txid) {
            std::collections::hash_map::Entry::Occupied(mut e) => {
                let t = e.get_mut();
                if t.state == TxConfirmState::Mined {
                    return;
                }
                // A duplicate delivery from a peer already credited is
                // noise (Core re-relays on the next trickle window).
                let fresh = t.peers.insert(p);
                if fresh && t.state == TxConfirmState::Unverified && t.peers.len() >= 2 {
                    // The second distinct peer upgraded it (PLAN §5.9) —
                    // under F17's rest (P4-A2-4) ONLY when the relaying
                    // peers sit in different /16s (`would_differ`). A
                    // same-/16 second delivery changes nothing observable:
                    // the state stays Unverified and no event fires (a
                    // later delivery from a different /16 still upgrades).
                    if would_differ {
                        t.state = TxConfirmState::Verified;
                        events.push(MempoolEvent::Seen {
                            tx,
                            txid,
                            peers: t.peers.iter().copied().collect(),
                            one_peer: false,
                        });
                    }
                }
            }
            std::collections::hash_map::Entry::Vacant(e) => {
                // First delivery: unverified — one peer, one word.
                e.insert(Tracked {
                    state: TxConfirmState::Unverified,
                    peers: [p].into_iter().collect(),
                    locked: false,
                });
                events.push(MempoolEvent::Seen {
                    tx,
                    txid,
                    peers: vec![p],
                    one_peer,
                });
            }
        }
    }

    /// A lock frame from peer `p` (Core sends both forms under `islock`).
    fn on_lock(
        &mut self,
        p: usize,
        payload: IsLockPayload,
        events: &mut Vec<MempoolEvent>,
    ) -> Result<(), MempoolError> {
        // Spork 2 off: InstantSend is off and nothing waits — a lock
        // frame is simply ignored (it is untrusted anyway).
        if !self.instant_send {
            return Ok(());
        }
        let IsLockPayload::IsdLock(isd) = payload else {
            // The legacy form: P3-A5-1 verifies the deterministic
            // shape only. Current networks broadcast deterministic
            // locks, so this branch is defensive.
            return Ok(());
        };
        let txid = isd.txid;
        // A lock that fails verification is DROPPED, not an error (P4-A5-F1):
        // Core scores the sender and moves on (quorums_instantsend.cpp
        // 775-793 / 958-966), so one bad or old lock from one peer must not
        // stall the sync — `drive_to_steady` retries every 5 s and would get
        // the same lock back forever (three red gates on main). The tx stays
        // untouched (no `Tracked` entry, state or event) and the mempool
        // phase carries on. Only a wiring bug (no cycle lookup, `NoVerifier`)
        // or a peer transport error (`MempoolError::Peer`, from
        // `on_inv`/`request_*`) still ends the phase.
        if let Err(source) = preverify_isdlock(&isd) {
            self.drop_lock(
                p,
                &isd,
                None,
                &MempoolError::BadLock { peer: p, source }.to_string(),
            );
            return Ok(());
        }
        let Some(lookup) = self.cycle_lookup.as_deref() else {
            // No header lookup wired: a wiring bug like `NoVerifier`, not a
            // peer misbehaviour (Core always has its block index). Dropping
            // here would drop every lock quietly and nothing would ever turn
            // Instant, so it still ends the phase (P4-A5-R2 finding 2).
            return Err(MempoolError::CycleBlockUnknown(isd.cycle_hash));
        };
        let Some(cycle_height) = lookup(&isd.cycle_hash) else {
            // The cycle block is not in our headers yet: drop it (Core would
            // drop it as unknown-cycle; a later sync re-checks it).
            self.drop_lock(
                p,
                &isd,
                None,
                &MempoolError::CycleBlockUnknown(isd.cycle_hash).to_string(),
            );
            return Ok(());
        };
        let Some(verifier) = self.verifier.as_deref() else {
            // InstantSend is on but no verifier was attached — a wiring bug,
            // not a peer misbehaviour: still ends the phase.
            return Err(MempoolError::NoVerifier);
        };
        // Core's ProcessMessageInstantSendLock gate: the cycle block must
        // sit on a DKG interval boundary — otherwise the peer misbehaves.
        let interval = verifier.dkg_interval();
        if interval > 0 && cycle_height % u64::from(interval) != 0 {
            self.drop_lock(
                p,
                &isd,
                Some(cycle_height),
                &MempoolError::BadLockCycle {
                    height: cycle_height,
                    interval,
                    peer: p,
                }
                .to_string(),
            );
            return Ok(());
        }
        let check = match verifier.verify(&isd, cycle_height, self.tip) {
            Ok(check) => check,
            Err(e) => {
                self.drop_lock(
                    p,
                    &isd,
                    Some(cycle_height),
                    &MempoolError::Verify(e).to_string(),
                );
                return Ok(());
            }
        };
        match check {
            IsdLockCheck::Verified { .. } => {
                let entry = self.tracked.entry(txid).or_insert(Tracked {
                    state: if self.mined_at.remove(&txid).is_some() {
                        TxConfirmState::Mined
                    } else {
                        TxConfirmState::Unverified
                    },
                    peers: BTreeSet::new(),
                    locked: false,
                });
                // Fire `Locked` once, on the transition. A re-delivered
                // lock (second peer's getdata answer) must not repeat it;
                // a mined tx is already confirmed — the lock is history.
                if !entry.locked && entry.state != TxConfirmState::Mined {
                    entry.locked = true;
                    entry.state = TxConfirmState::Instant;
                    events.push(MempoolEvent::Locked { txid });
                }
            }
            // No quorum verified the signature: untrusted — drop it (the
            // caller scores the peer from `dropped_locks`; Core: Misbehaving 100).
            IsdLockCheck::Rejected => {
                self.drop_lock(
                    p,
                    &isd,
                    Some(cycle_height),
                    &MempoolError::LockRejected { peer: p, txid }.to_string(),
                );
            }
        }
        Ok(())
    }

    /// Drop a lock that failed verification (P4-A5-F1): log one line (kind,
    /// peer, txid, cycle height-or-hash, tip, why) and count it. The tx is
    /// left untouched — no `Tracked` entry, state or event — so the mempool
    /// phase carries on. `cycle_height` is `Some` once the cycle block was
    /// resolved (bad cycle / verify / rejected) and `None` before that (bad
    /// lock, unknown cycle), where the cycle HASH is logged instead.
    fn drop_lock(&mut self, peer: usize, isd: &IsdLock, cycle_height: Option<u64>, why: &str) {
        self.dropped_locks += 1;
        let cycle = match cycle_height {
            Some(h) => format!("height {h}"),
            None => format!("hash {}", isd.cycle_hash.to_display_hex()),
        };
        eprintln!(
            "mempool: isdlock dropped (peer {peer}): txid {}, cycle {} (tip {}): {why}",
            isd.txid.to_display_hex(),
            cycle,
            self.tip
        );
    }

    /// A `merkleblock` from peer `p`: PROVE it against our stored headers
    /// (Fable F14) before it may mark anything mined. A merkleblock whose
    /// header we have not stored — or no lookup is wired at all — is
    /// ignored: no `mined_at`, no `Gone`; the next sync's scan proves a
    /// real block. A stored header whose stored merkle root does not match
    /// the PMT's recomputed root is a forged proof: ignore it, log the
    /// peer index, count it — and NEVER abort `step` (today any step error
    /// ends the whole mempool phase). Only a proven match marks its PMT
    /// txids mined, at the stored header's height and hash (never the tip).
    fn on_merkle_block(
        &mut self,
        p: usize,
        mb: rl_p2p::MerkleBlock,
        events: &mut Vec<MempoolEvent>,
    ) -> Result<(), MempoolError> {
        let mut d = Decoder::new(&mb.header);
        let header = BlockHeader::decode(&mut d)
            .map_err(|e| MempoolError::BadMerkleBlock(format!("header: {e}")))?;
        let prim =
            decode_pmt(&mb.mtree).map_err(|e| MempoolError::BadMerkleBlock(format!("pmt: {e}")))?;
        let matches = prim
            .extract_matches()
            .map_err(|e| MempoolError::BadMerkleBlock(format!("pmt matches: {e}")))?;
        // The proof: look the header up in the chain we stored.
        let Some((height, stored_root)) = self
            .header_lookup
            .as_deref()
            .and_then(|lookup| lookup(&header.hash()))
        else {
            // Unknown header (or no lookup wired): unprovable — ignore.
            return Ok(());
        };
        if matches.root != stored_root {
            // The tree proves a different block than the header names —
            // Fable F14's forgery. Reject and count it; keep stepping.
            self.forged_merkle_blocks += 1;
            eprintln!(
                "live mempool: forged merkleblock from peer {p}: header {} (PMT root {} != stored root {})",
                header.hash().to_display_hex(),
                matches.root.to_display_hex(),
                stored_root.to_display_hex()
            );
            return Ok(());
        }
        for txid in matches.txids {
            self.mined_at.insert(txid, header.hash());
            if let Some(t) = self.tracked.get_mut(&txid)
                && t.state != TxConfirmState::Mined
            {
                t.state = TxConfirmState::Mined;
                events.push(MempoolEvent::Gone {
                    txid,
                    height,
                    block_hash: header.hash(),
                });
            }
        }
        Ok(())
    }
}
