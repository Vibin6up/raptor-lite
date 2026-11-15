//! P4-A5-F1 — a lock that FAILS verification is dropped, and the mempool
//! phase carries on.
//!
//! On mainnet one peer with one bad (or old) `isdlock` used to turn the whole
//! sync red: `on_lock` returned `Err` for any lock it could not use, and
//! `drive_to_steady` retries every 5 s and gets the same lock back forever
//! ("isdlock rejected by every quorum … retrying in 5 s" — three red gates).
//! Core scores the sender and drops the lock (`quorums_instantsend.cpp`
//! 775-793 / 958-966). So the watcher now logs one line, counts the drop,
//! leaves the tx untouched and returns `Ok(())` — while a wiring bug (no
//! cycle lookup, `NoVerifier`) and peer transport errors still end the phase.
//!
//! Scripted peers, no node (same `ScriptedPeer` pattern as `mempool_forged.rs`).
//!
//! ```sh
//! cargo test -p rl-spv --test it mempool_bad_lock
//! ```

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::{HashSet, VecDeque};
use std::time::Duration;

use rl_p2p::{IsLockPayload, IsdLock};
use rl_primitives::hash::Hash256;
use rl_primitives::tx::{OutPoint, RawTx};

use rl_spv::bloom::BloomFilter;
use rl_spv::mempool::watch::{
    LockVerifier, MempoolError, MempoolEvent, MempoolWatcher, TxConfirmState,
};
use rl_spv::mempool::{IsdLockCheck, IsdLockError, IsdLockPreVerifyError};
use rl_spv::scan::peer::{MempoolPeer, ScanMessage};
use rl_spv::scan::{PeerError, ScanPeer};

// --------------------------------------------------------------------
// Fixture helpers
// --------------------------------------------------------------------

/// One deterministic test transaction (distinct `nlocktime` ⇒ distinct,
/// non-null txid).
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

/// A lock over `txid` with the given `cycle_hash`, shaped to PASS the
/// structural preverify (non-null txid, one input, no duplicate): the only
/// thing that can fail it from here on is the verification itself.
fn make_lock(txid: Hash256, cycle_hash: Hash256) -> IsdLock {
    IsdLock {
        version: 1,
        inputs: vec![OutPoint {
            txid: Hash256::of(b"input-outpoint"),
            vout: 0,
        }],
        txid,
        cycle_hash,
        signature: [0u8; 96],
    }
}

/// A scripted [`LockVerifier`]: rejects the txids in `reject`, returns
/// `Verified` for the rest, or fails every check when `fail_all`.
struct StubVerifier {
    interval: u32,
    reject: HashSet<[u8; 32]>,
    fail_all: bool,
}

impl LockVerifier for StubVerifier {
    fn verify(
        &self,
        isd: &IsdLock,
        _cycle_height: u64,
        _tip: u64,
    ) -> Result<IsdLockCheck, IsdLockError> {
        if self.fail_all {
            return Err(IsdLockError::PreVerify(IsdLockPreVerifyError::NullTxid));
        }
        if self.reject.contains(isd.txid.as_bytes()) {
            Ok(IsdLockCheck::Rejected)
        } else {
            Ok(IsdLockCheck::Verified {
                quorum_hash: [7u8; 32],
            })
        }
    }

    fn dkg_interval(&self) -> u32 {
        self.interval
    }
}

// --------------------------------------------------------------------
// Scripted mempool peer (pattern: `tests/mempool_forged.rs`)
// --------------------------------------------------------------------

/// An in-memory [`MempoolPeer`] with a scripted message queue — the peer's
/// whole future is the queue.
struct ScriptedPeer {
    queue: VecDeque<ScanMessage>,
}

impl ScriptedPeer {
    fn new() -> Self {
        Self {
            queue: VecDeque::new(),
        }
    }

    fn enqueue(&mut self, msg: ScanMessage) {
        self.queue.push_back(msg);
    }
}

impl ScanPeer for ScriptedPeer {
    fn load_filter(&mut self, _filter: &BloomFilter) -> Result<(), PeerError> {
        Ok(())
    }

    fn request_filtered_blocks(&mut self, _heights: &[u64]) -> Result<(), PeerError> {
        Ok(())
    }

    fn request_txs(&mut self, _txids: &[Hash256]) -> Result<(), PeerError> {
        Ok(())
    }

    fn add_elements(&mut self, _items: &[Vec<u8>]) -> Result<(), PeerError> {
        Ok(())
    }

    fn next_message(&mut self) -> Option<ScanMessage> {
        self.queue.pop_front()
    }
}

impl MempoolPeer for ScriptedPeer {
    fn request_mempool(&mut self) -> Result<(), PeerError> {
        Ok(())
    }

    fn request_invs(&mut self, _invs: &[rl_p2p::Inv]) -> Result<(), PeerError> {
        Ok(())
    }
}

/// Build a watcher with InstantSend ON (the precondition for the lock path)
/// and tip 100. `cycle`, when `Some((h, H))`, resolves only hash `h` to
/// height `H` (everything else is unknown); `None` wires no lookup at all.
fn watcher(
    peers: Vec<ScriptedPeer>,
    verifier: Option<Box<dyn LockVerifier>>,
    cycle: Option<(Hash256, u64)>,
) -> MempoolWatcher<ScriptedPeer> {
    let mut w = MempoolWatcher::new(peers, true);
    w.set_tip(100);
    if let Some((c, h)) = cycle {
        w.with_cycle_lookup(move |h2| if *h2 == c { Some(h) } else { None });
    }
    if let Some(v) = verifier {
        w.with_verifier(v);
    }
    w
}

// --------------------------------------------------------------------
// Tests
// --------------------------------------------------------------------

/// **Stall:** a rejected lock followed by its tx. Pre-fix the lock `Err`'d
/// and the whole phase red-looped; now `drain_until_settled` is `Ok`, the tx
/// is Seen (Unverified) and NOT Instant, and the lock is counted once.
#[test]
fn rejected_lock_is_dropped_and_phase_carries_on() {
    let cycle = Hash256::of(b"cycle");
    let a = make_tx(1);
    let mut peer = ScriptedPeer::new();
    peer.enqueue(ScanMessage::IsLock(IsLockPayload::IsdLock(make_lock(
        a.txid(),
        cycle,
    ))));
    peer.enqueue(ScanMessage::Tx(a.clone()));

    let verifier = StubVerifier {
        interval: 10,
        reject: HashSet::from([*a.txid().as_bytes()]),
        fail_all: false,
    };
    let mut w = watcher(vec![peer], Some(Box::new(verifier)), Some((cycle, 10)));

    let events = w
        .drain_until_settled(
            Duration::from_millis(50),
            Duration::from_secs(5),
            Duration::from_millis(10),
        )
        .expect("a rejected lock must not end the phase");

    assert!(
        matches!(w.state(&a.txid()), Some(TxConfirmState::Unverified)),
        "the tx is Seen (Unverified), not gated behind the lock (events: {events:?})"
    );
    assert!(
        !w.is_instant(&a.txid()),
        "a rejected lock must not mark the tx Instant"
    );
    assert_eq!(w.dropped_locks(), 1, "the rejected lock is counted once");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, MempoolEvent::Locked { .. })),
        "no Locked event fires for a rejected lock (events: {events:?})"
    );
}

/// **Mixed:** a rejected lock (peer 0, tx A) and a verified lock (peer 1,
/// tx B) arrive together. The verified one makes B Instant with exactly one
/// `Locked` event; the rejected one is dropped and leaves A untouched.
#[test]
fn one_rejected_and_one_verified_lock() {
    let cycle = Hash256::of(b"cycle");
    let a = make_tx(10);
    let b = make_tx(11);
    let mut p0 = ScriptedPeer::new();
    p0.enqueue(ScanMessage::IsLock(IsLockPayload::IsdLock(make_lock(
        a.txid(),
        cycle,
    ))));
    let mut p1 = ScriptedPeer::new();
    p1.enqueue(ScanMessage::IsLock(IsLockPayload::IsdLock(make_lock(
        b.txid(),
        cycle,
    ))));
    p1.enqueue(ScanMessage::Tx(b.clone()));

    let verifier = StubVerifier {
        interval: 10,
        reject: HashSet::from([*a.txid().as_bytes()]),
        fail_all: false,
    };
    let mut w = watcher(vec![p0, p1], Some(Box::new(verifier)), Some((cycle, 10)));

    let events = w
        .drain_until_settled(
            Duration::from_millis(50),
            Duration::from_secs(5),
            Duration::from_millis(10),
        )
        .expect("a rejected lock alongside a verified one must not end the phase");

    assert!(
        w.is_instant(&b.txid()),
        "the verified lock marks tx B Instant (events: {events:?})"
    );
    assert!(
        !w.is_instant(&a.txid()),
        "the rejected lock must not mark tx A Instant"
    );
    assert!(
        w.state(&a.txid()).is_none(),
        "the rejected lock leaves tx A untouched (no Tracked entry)"
    );
    let locked = events
        .iter()
        .filter(|e| matches!(e, MempoolEvent::Locked { .. }))
        .count();
    assert_eq!(locked, 1, "exactly one Locked event, for the verified lock");
    assert_eq!(w.dropped_locks(), 1, "only the rejected lock is dropped");
}

/// An unknown cycle block (the `cycleHash` is not in our chain) is dropped:
/// `step` is `Ok`, the tx is untouched, the lock is counted.
#[test]
fn unknown_cycle_block_is_dropped() {
    let cycle = Hash256::of(b"unknown-cycle");
    let a = make_tx(20);
    let mut peer = ScriptedPeer::new();
    peer.enqueue(ScanMessage::IsLock(IsLockPayload::IsdLock(make_lock(
        a.txid(),
        cycle,
    ))));

    let verifier = StubVerifier {
        interval: 10,
        reject: HashSet::new(),
        fail_all: false,
    };
    // The lookup resolves a DIFFERENT hash → this cycle block is unknown.
    let mut w = watcher(
        vec![peer],
        Some(Box::new(verifier)),
        Some((Hash256::of(b"other"), 10)),
    );

    let events = w
        .step()
        .expect("an unknown cycle block must not end the phase");
    assert_eq!(w.dropped_locks(), 1);
    assert!(
        w.state(&a.txid()).is_none(),
        "the tx is untouched (no entry)"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, MempoolEvent::Locked { .. }))
    );
}

/// An off-interval cycle height (`height % dkgInterval != 0`, Core's
/// `ProcessMessageInstantSendLock` misbehaviour gate) is dropped.
#[test]
fn off_interval_cycle_height_is_dropped() {
    let cycle = Hash256::of(b"cycle");
    let a = make_tx(30);
    let mut peer = ScriptedPeer::new();
    peer.enqueue(ScanMessage::IsLock(IsLockPayload::IsdLock(make_lock(
        a.txid(),
        cycle,
    ))));

    let verifier = StubVerifier {
        interval: 10,
        reject: HashSet::new(),
        fail_all: false,
    };
    // Cycle resolves to height 7; 7 % 10 != 0 → off the DKG boundary.
    let mut w = watcher(vec![peer], Some(Box::new(verifier)), Some((cycle, 7)));

    let events = w
        .step()
        .expect("an off-interval cycle must not end the phase");
    assert_eq!(w.dropped_locks(), 1);
    assert!(
        w.state(&a.txid()).is_none(),
        "the tx is untouched (no entry)"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, MempoolEvent::Locked { .. }))
    );
}

/// A `Verify` error (the quorum signature did not verify) is dropped: the
/// tx stays untouched, the lock is counted, `step` is `Ok`.
#[test]
fn verify_failure_is_dropped() {
    let cycle = Hash256::of(b"cycle");
    let a = make_tx(40);
    let mut peer = ScriptedPeer::new();
    peer.enqueue(ScanMessage::IsLock(IsLockPayload::IsdLock(make_lock(
        a.txid(),
        cycle,
    ))));

    // interval 10, height 10 → 10 % 10 == 0 passes the boundary gate; then
    // the verifier fails.
    let verifier = StubVerifier {
        interval: 10,
        reject: HashSet::new(),
        fail_all: true,
    };
    let mut w = watcher(vec![peer], Some(Box::new(verifier)), Some((cycle, 10)));

    let events = w.step().expect("a verify failure must not end the phase");
    assert_eq!(w.dropped_locks(), 1);
    assert!(
        w.state(&a.txid()).is_none(),
        "the tx is untouched (no entry)"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, MempoolEvent::Locked { .. }))
    );
}

/// **Still ends the phase:** InstantSend is on, the cycle resolves, but no
/// [`LockVerifier`] was attached — a wiring bug, not a peer misbehaviour.
/// `step` returns `Err(NoVerifier)` (the tx is still untouched).
#[test]
fn no_verifier_still_ends_the_phase() {
    let cycle = Hash256::of(b"cycle");
    let a = make_tx(50);
    let mut peer = ScriptedPeer::new();
    peer.enqueue(ScanMessage::IsLock(IsLockPayload::IsdLock(make_lock(
        a.txid(),
        cycle,
    ))));

    let mut w = watcher(vec![peer], None, Some((cycle, 10)));
    let err = w
        .step()
        .expect_err("no verifier while InstantSend is on still ends the phase");
    assert!(
        matches!(err, MempoolError::NoVerifier),
        "the error must be NoVerifier, got {err:?}"
    );
    assert!(w.state(&a.txid()).is_none(), "the tx stays untouched");
}

/// **Still ends the phase (P4-A5-R2 finding 2):** InstantSend is on and a
/// verifier is attached, but no cycle lookup was wired — a wiring bug like
/// `NoVerifier`. Dropping would drop every lock quietly, so `step` returns
/// `Err(CycleBlockUnknown)` and the tx stays untouched.
#[test]
fn no_cycle_lookup_still_ends_the_phase() {
    let cycle = Hash256::of(b"cycle");
    let a = make_tx(60);
    let mut peer = ScriptedPeer::new();
    peer.enqueue(ScanMessage::IsLock(IsLockPayload::IsdLock(make_lock(
        a.txid(),
        cycle,
    ))));

    let verifier = StubVerifier {
        interval: 10,
        reject: HashSet::new(),
        fail_all: false,
    };
    let mut w = watcher(vec![peer], Some(Box::new(verifier)), None);
    let err = w
        .step()
        .expect_err("no cycle lookup while InstantSend is on still ends the phase");
    assert!(
        matches!(&err, MempoolError::CycleBlockUnknown(h) if *h == cycle),
        "the error must be CycleBlockUnknown for the lock's cycle, got {err:?}"
    );
    assert_eq!(w.dropped_locks(), 0, "a wiring bug is not a dropped lock");
    assert!(w.state(&a.txid()).is_none(), "the tx stays untouched");
}

/// **Bad lock (P4-A5-R2 finding 1):** locks that fail the structural
/// preverify (`MempoolError::BadLock`: a null txid, no inputs, a duplicate
/// input) are dropped at `on_lock`'s first gate, before any lookup or
/// verification — even with a verifier that would say `Verified` to
/// anything. Nothing turns Instant, nothing is tracked, the phase carries on.
#[test]
fn structurally_bad_locks_are_dropped() {
    let cycle = Hash256::of(b"cycle");
    let a = make_tx(70);
    let b = make_tx(71);
    let null_txid = make_lock(Hash256::ZERO, cycle);
    let mut no_inputs = make_lock(a.txid(), cycle);
    no_inputs.inputs.clear();
    let mut dup_input = make_lock(b.txid(), cycle);
    dup_input.inputs.push(dup_input.inputs[0]);
    let mut peer = ScriptedPeer::new();
    for lock in [null_txid, no_inputs, dup_input] {
        peer.enqueue(ScanMessage::IsLock(IsLockPayload::IsdLock(lock)));
    }

    let verifier = StubVerifier {
        interval: 10,
        reject: HashSet::new(),
        fail_all: false,
    };
    let mut w = watcher(vec![peer], Some(Box::new(verifier)), Some((cycle, 10)));

    let events = w
        .drain_until_settled(
            Duration::from_millis(50),
            Duration::from_secs(5),
            Duration::from_millis(10),
        )
        .expect("a structurally bad lock must not end the phase");
    assert_eq!(w.dropped_locks(), 3, "each bad lock is counted once");
    for txid in [Hash256::ZERO, a.txid(), b.txid()] {
        assert!(w.state(&txid).is_none(), "the tx stays untouched");
        assert!(
            !w.is_instant(&txid),
            "a bad lock must not mark a tx Instant"
        );
    }
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, MempoolEvent::Locked { .. })),
        "no Locked event fires for a bad lock (events: {events:?})"
    );
}
