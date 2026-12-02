//! P6-V43 (finding 049): what a payment shows when only one mempool peer
//! can relay it.
//!
//! With exactly two mempool peers the split keeps privacy first: each
//! watched item goes to ONE of them (no peer sees the whole watch set), so
//! the one peer that holds the address a payment pays is the only one that
//! can relay it. The watcher's second-relay rule (two peers in different
//! /16s) can then never be met: the payment stays `Unverified` until a
//! block, and the watcher says why (`Seen.one_peer`). The same holds when
//! every peer sharing the item sits in the deliverer's /16.
//!
//! Scripted peers that honour their bloom filter like Core does, no node.
//!
//! ```sh
//! cargo test -p rl-spv --test it mempool_two_peers
//! ```

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::VecDeque;
use std::time::Duration;

use rand::SeedableRng;
use rand::rngs::StdRng;
use rl_p2p::{Inv, InvType};
use rl_primitives::Hash160;
use rl_primitives::hash::Hash256;
use rl_primitives::tx::{RawTx, TxOut};

use rl_spv::bloom::BloomFilter;
use rl_spv::bloom::policy::{ScanLoad, WatchSet, mempool_load_in, mempool_relay_partners};
use rl_spv::mempool::watch::{MempoolEvent, MempoolWatcher, TxConfirmState};
use rl_spv::scan::peer::{MempoolPeer, ScanMessage};
use rl_spv::scan::{PeerError, ScanPeer};

/// Any 32 bytes: the split's stability, not the key's secrecy, is tested.
const KEY: [u8; 32] = [7u8; 32];

/// Fast windows (production: 3 s quiet / 20 s cap / 100 ms poll).
const QUIET: Duration = Duration::from_millis(150);
const CAP: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(10);

/// Two /16 keys (the watcher's `with_peer_networks` values).
const NET_A: u64 = 0x0a01;
const NET_B: u64 = 0x5d02;
const NET_C: u64 = 0xc633;

/// The wallet's watched addresses: the one the payment pays plus a few more
/// (so each share holds something).
fn watch(paid: Hash160) -> WatchSet {
    let mut hash160s = vec![paid];
    hash160s.extend((1u8..12).map(|i| Hash160::of(&[i; 20])));
    WatchSet {
        hash160s,
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    }
}

/// A payment to `h`: one P2PKH output (`OP_DUP OP_HASH160 <h>
/// OP_EQUALVERIFY OP_CHECKSIG`), so `h` is a data push Core's filter
/// matches.
fn paying(h: Hash160) -> RawTx {
    let mut script = vec![0x76, 0xa9, 0x14];
    script.extend_from_slice(h.as_bytes());
    script.extend_from_slice(&[0x88, 0xac]);
    RawTx {
        version: 3,
        tx_type: 0,
        inputs: Vec::new(),
        outputs: vec![TxOut {
            value: 150_000_000,
            script,
        }],
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

/// A peer that honours its bloom filter: its `mempool` dump announces the
/// payment only when the loaded filter matches the address it pays (a data
/// push in an output script, BIP37); `getdata` answers with the tx.
struct FilterPeer {
    filter: Option<BloomFilter>,
    paid: Hash160,
    tx: RawTx,
    queue: VecDeque<ScanMessage>,
}

impl FilterPeer {
    fn new(paid: Hash160, tx: RawTx) -> Self {
        Self {
            filter: None,
            paid,
            tx,
            queue: VecDeque::new(),
        }
    }
}

impl ScanPeer for FilterPeer {
    fn load_filter(&mut self, filter: &BloomFilter) -> Result<(), PeerError> {
        self.filter = Some(filter.clone());
        Ok(())
    }

    fn request_filtered_blocks(&mut self, _heights: &[u64]) -> Result<(), PeerError> {
        Ok(())
    }

    fn request_txs(&mut self, txids: &[Hash256]) -> Result<(), PeerError> {
        if txids.contains(&self.tx.txid()) {
            self.queue.push_back(ScanMessage::Tx(self.tx.clone()));
        }
        Ok(())
    }

    fn add_elements(&mut self, _items: &[Vec<u8>]) -> Result<(), PeerError> {
        Ok(())
    }

    fn next_message(&mut self) -> Option<ScanMessage> {
        self.queue.pop_front()
    }
}

impl MempoolPeer for FilterPeer {
    fn request_mempool(&mut self) -> Result<(), PeerError> {
        if self
            .filter
            .as_ref()
            .is_some_and(|f| f.contains(self.paid.as_bytes()))
        {
            self.queue.push_back(ScanMessage::Inv(vec![Inv {
                inv_type: InvType::Tx,
                hash: self.tx.txid(),
            }]));
        }
        Ok(())
    }

    fn request_invs(&mut self, _invs: &[Inv]) -> Result<(), PeerError> {
        Ok(())
    }
}

/// The peers (by share index) whose filter matches `h`.
fn matching(load: &ScanLoad<usize>, h: Hash160) -> Vec<usize> {
    load.filters()
        .iter()
        .enumerate()
        .filter(|(_, f)| f.contains(h.as_bytes()))
        .map(|(i, _)| i)
        .collect()
}

/// One mempool round the way the live phase runs it: the split over
/// `networks`, each peer's filter loaded, the /16 keys and the split's relay
/// partners given to the watcher, `mempool` asked, drained until settled.
/// Returns the load, the round's events and the payment's final state.
fn round(
    networks: &[u64],
    paid: Hash160,
    seed: u64,
) -> (ScanLoad<usize>, Vec<MempoolEvent>, Option<TxConfirmState>) {
    let set = watch(paid);
    let load = mempool_load_in(&set, networks, &KEY, &mut StdRng::seed_from_u64(seed));
    let filters = load.filters();
    let tx = paying(paid);
    let mut peers: Vec<FilterPeer> = (0..networks.len())
        .map(|_| FilterPeer::new(paid, tx.clone()))
        .collect();
    for (p, f) in peers.iter_mut().zip(&filters) {
        p.load_filter(f).unwrap();
    }
    let mut w = MempoolWatcher::new(peers, false);
    w.with_peer_networks(networks.to_vec());
    w.with_relay_partners(mempool_relay_partners(&load));
    w.request_mempool().unwrap();
    let events = w.drain_until_settled(QUIET, CAP, POLL).unwrap();
    let state = w.state(&tx.txid());
    (load, events, state)
}

/// The payment's `Seen` events, as (peers, one_peer).
fn seens(events: &[MempoolEvent], txid: Hash256) -> Vec<(Vec<usize>, bool)> {
    events
        .iter()
        .filter_map(|e| match e {
            MempoolEvent::Seen {
                tx,
                peers,
                one_peer,
                ..
            } if tx.txid() == txid => Some((peers.clone(), *one_peer)),
            _ => None,
        })
        .collect()
}

/// n = 2, the two peers in different /16s: the address the payment pays is
/// on ONE peer's filter (privacy split kept), only that peer relays it, the
/// payment stays `Unverified`, and its `Seen` carries the one-peer reason.
#[test]
fn two_peers_one_holder_stays_unverified_and_says_why() {
    let paid = Hash160::of(b"v43 paid address");
    let txid = paying(paid).txid();
    let (load, events, state) = round(&[NET_A, NET_B], paid, 3);

    // The privacy split: the paid address sits in exactly one share, and
    // the other peer's filter does not match it (no false positive here).
    let holders: Vec<usize> = (0..2)
        .filter(|&i| load.shares[i].hash160s.contains(&paid))
        .collect();
    assert_eq!(holders.len(), 1, "two peers: one holder per item");
    assert_eq!(
        matching(&load, paid),
        holders,
        "only the holder's filter matches"
    );
    // No peer holds the whole watch set.
    for s in &load.shares {
        assert!(s.hash160s.len() < watch(paid).hash160s.len());
    }

    assert_eq!(
        seens(&events, txid),
        vec![(holders.clone(), true)],
        "one Seen from the one holder, flagged one_peer"
    );
    assert_eq!(state, Some(TxConfirmState::Unverified));
}

/// n = 3, all one /16 (the gate on): both holders relay the payment, but a
/// second relay from the same /16 never counts, so the first `Seen` already
/// carries the one-peer reason and the payment stays `Unverified`.
#[test]
fn holders_in_one_sixteen_say_why_too() {
    let paid = Hash160::of(b"v43 paid address");
    let txid = paying(paid).txid();
    let (load, events, state) = round(&[NET_A, NET_A, NET_A], paid, 4);
    let holders: Vec<usize> = (0..3)
        .filter(|&i| load.shares[i].hash160s.contains(&paid))
        .collect();
    assert_eq!(holders.len(), 2, "still two holders in one /16");
    let s = seens(&events, txid);
    assert_eq!(s.len(), 1, "the same-/16 second relay emits nothing: {s:?}");
    assert!(s[0].1, "flagged one_peer");
    assert_eq!(state, Some(TxConfirmState::Unverified));
}

/// Control, n = 3 in three /16s: the payment's two holders are in different
/// /16s, both relay it, it is `Verified`, and no `Seen` claims one peer.
#[test]
fn holders_in_two_sixteens_verify_and_claim_nothing() {
    let paid = Hash160::of(b"v43 paid address");
    let txid = paying(paid).txid();
    let (_load, events, state) = round(&[NET_A, NET_B, NET_C], paid, 5);
    let s = seens(&events, txid);
    assert_eq!(s.len(), 2, "first relay + the upgrade: {s:?}");
    assert!(s.iter().all(|(_, one)| !one), "no one-peer claim: {s:?}");
    assert_eq!(s[1].0.len(), 2);
    assert_eq!(state, Some(TxConfirmState::Verified));
}
