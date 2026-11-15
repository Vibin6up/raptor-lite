//! P3-H1 — the mempool merkleblock is PROVEN against our stored headers
//! (Fable F14).
//!
//! Scripted peers, no node. Pre-fix, `on_merkle_block` trusted whatever a
//! merkleblock claimed: a peer that delivers `tx T` and then a merkleblock
//! with ANY header and a PMT whose root is `txid(T)` made `T` Confirmed —
//! and Final six tips later. Now the watcher looks the merkleblock's
//! header up in the chain we stored (`MempoolWatcher::with_header_lookup`)
//! and accepts a PMT match only when the tree's recomputed root equals the
//! stored header's merkle root. An unknown header (or no lookup wired at
//! all) is ignored — no `mined_at`, no `Gone`; the next sync's scan proves
//! a real block. A known header with a wrong root is ignored, logged and
//! counted, and never aborts `step`. A proven match sends `Gone` carrying
//! the STORED header's height and hash — never the tip.
//!
//! ```sh
//! cargo test -p rl-spv --test it mempool_forged
//! ```

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::{HashMap, VecDeque};

use rl_p2p::pmt::PartialMerkleTree as WirePmt;
use rl_p2p::{Inv, MerkleBlock};
use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{Decoder, Encoder};
use rl_primitives::hash::Hash256;
use rl_primitives::merkle::{PartialMerkleTree, merkle_root};
use rl_primitives::tx::RawTx;
use rl_primitives::{Decodable, Encodable};

use rl_spv::bloom::BloomFilter;
use rl_spv::mempool::watch::{MempoolEvent, MempoolWatcher, TxConfirmState};
use rl_spv::scan::peer::{MempoolPeer, ScanMessage};
use rl_spv::scan::{PeerError, ScanPeer};

/// Unix clock constant for the test headers.
const NOW: u32 = 1_700_000_000;

// --------------------------------------------------------------------
// Fixture helpers
// --------------------------------------------------------------------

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

/// One test block: a header over `txids` with a valid merkle root.
struct Block {
    header: BlockHeader,
}

fn build_block(txids: &[Hash256], nonce: u32) -> Block {
    let header = BlockHeader {
        version: 3,
        prev_block: Hash256::ZERO,
        merkle_root: merkle_root(txids),
        time: NOW + nonce,
        bits: 0x1d00_ffff,
        nonce,
    };
    Block { header }
}

/// The 80-byte wire encoding of a header.
fn header_bytes(h: &BlockHeader) -> [u8; 80] {
    let mut e = Encoder::new();
    h.encode(&mut e).unwrap();
    let v = e.finish();
    assert_eq!(v.len(), 80, "header must encode to 80 bytes");
    let mut out = [0u8; 80];
    out.copy_from_slice(&v);
    out
}

/// Convert the primitives-layer PMT to the wire-level PMT (rl-p2p) that
/// `MerkleBlock` carries.
fn to_wire(p: &PartialMerkleTree) -> WirePmt {
    let mut e = Encoder::new();
    p.encode(&mut e).unwrap();
    let raw = e.finish();
    let mut d = Decoder::new(&raw);
    WirePmt::decode(&mut d).unwrap()
}

/// A BIP37 merkleblock: `header` + a PMT over `txids` matching exactly
/// `matched` (wire: header + PMT only, per Core `CMerkleBlock`).
fn merkleblock(header: &BlockHeader, txids: &[Hash256], matched: &[bool]) -> MerkleBlock {
    let pmt = PartialMerkleTree::build(txids, matched);
    MerkleBlock {
        header: header_bytes(header),
        mtree: to_wire(&pmt),
    }
}

/// The stored-header source for a single block: its hash → (height,
/// stored merkle root), as `live/mod.rs` builds it from the `pairs` read
/// out of the store.
fn stored_headers(block: &Block, height: u64) -> HashMap<Hash256, (u64, Hash256)> {
    let mut map = HashMap::new();
    map.insert(block.header.hash(), (height, block.header.merkle_root));
    map
}

// --------------------------------------------------------------------
// Scripted mempool peer
// --------------------------------------------------------------------

/// An in-memory [`MempoolPeer`] with a scripted message queue — the peer's
/// whole future is the queue (same pattern as `tests/scan_core.rs`).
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

    fn request_invs(&mut self, _invs: &[Inv]) -> Result<(), PeerError> {
        Ok(())
    }
}

// --------------------------------------------------------------------
// Tests
// --------------------------------------------------------------------

/// Fable F14's attack, unprovable: a merkleblock with a header we never
/// stored (here: no lookup wired at all). No `Gone`, no `mined_at` — the
/// re-relayed tx after the block must stay `Unverified`, and `step`
/// survives.
#[test]
fn forged_header_without_lookup_sends_no_gone() {
    let t = make_tx(1);
    // The Fable F14 forgery: a header whose PMT root is txid(T).
    let forged = BlockHeader {
        version: 3,
        prev_block: Hash256::ZERO,
        merkle_root: t.txid(),
        time: NOW + 999,
        bits: 0x1d00_ffff,
        nonce: 999,
    };
    let mut peer = ScriptedPeer::new();
    peer.enqueue(ScanMessage::Tx(t.clone()));
    peer.enqueue(ScanMessage::MerkleBlock(merkleblock(
        &forged,
        &[t.txid()],
        &[true],
    )));
    // A re-relay of T after the block: had the forgery been trusted,
    // `mined_at` would be set and `on_tx` would mark T `Mined`.
    peer.enqueue(ScanMessage::Tx(t.clone()));

    let mut watcher = MempoolWatcher::new(vec![peer], false);
    let events = watcher
        .step()
        .expect("step survives an unprovable merkleblock");

    assert!(
        !events
            .iter()
            .any(|e| matches!(e, MempoolEvent::Gone { .. })),
        "an unproven header must not send Gone (events: {events:?})"
    );
    assert_eq!(
        watcher.state(&t.txid()),
        Some(TxConfirmState::Unverified),
        "re-relay after an ignored merkleblock stays Unverified (mined_at untouched)"
    );
    assert_eq!(watcher.forged_merkle_blocks(), 0);
}

/// Known header, wrong PMT root: the tree proves a different block than
/// the header names. Ignore it, count the mismatch, never abort `step`.
#[test]
fn known_header_wrong_root_is_ignored_and_counted() {
    let t = make_tx(2);
    let filler = make_tx(3);
    let block = build_block(&[t.txid(), filler.txid()], 41);
    let map = stored_headers(&block, 41);

    let mut peer = ScriptedPeer::new();
    peer.enqueue(ScanMessage::Tx(t.clone()));
    // The stored header, but a PMT that proves only T: recomputed root
    // = txid(T) != the header's stored merkle root.
    peer.enqueue(ScanMessage::MerkleBlock(merkleblock(
        &block.header,
        &[t.txid()],
        &[true],
    )));

    let mut watcher = MempoolWatcher::new(vec![peer], false);
    watcher.set_tip(100);
    watcher.with_header_lookup(move |h| map.get(h).copied());
    let events = watcher
        .step()
        .expect("a wrong-root block must never abort step");

    assert!(
        !events
            .iter()
            .any(|e| matches!(e, MempoolEvent::Gone { .. })),
        "a wrong-root block must not send Gone (events: {events:?})"
    );
    assert_eq!(
        watcher.state(&t.txid()),
        Some(TxConfirmState::Unverified),
        "the mismatch leaves the tx un-mined"
    );
    assert_eq!(
        watcher.forged_merkle_blocks(),
        1,
        "the root mismatch is counted"
    );
}

/// Known header, right PMT root: a real proof. `Gone` carries the stored
/// header's height and hash — with the tip far away, it must still be the
/// header's, and the tx ends `Mined`.
#[test]
fn proven_block_sends_gone_at_stored_height() {
    let t = make_tx(4);
    let filler = make_tx(5);
    let block = build_block(&[t.txid(), filler.txid()], 42);
    let map = stored_headers(&block, 41); // stored at height 41

    let mut peer = ScriptedPeer::new();
    peer.enqueue(ScanMessage::Tx(t.clone()));
    // The genuine PMT for this block: root == the stored merkle root.
    peer.enqueue(ScanMessage::MerkleBlock(merkleblock(
        &block.header,
        &[t.txid(), filler.txid()],
        &[true, false],
    )));

    let mut watcher = MempoolWatcher::new(vec![peer], false);
    watcher.set_tip(100);
    watcher.with_header_lookup(move |h| map.get(h).copied());
    let events = watcher.step().expect("a proven block steps cleanly");

    let gone = events.iter().find_map(|e| match e {
        MempoolEvent::Gone {
            txid,
            height,
            block_hash,
        } => Some((txid, *height, *block_hash)),
        _ => None,
    });
    assert_eq!(
        gone,
        Some((&t.txid(), 41, block.header.hash())),
        "Gone carries the stored header's height and hash, not the tip (events: {events:?})"
    );
    assert_eq!(watcher.state(&t.txid()), Some(TxConfirmState::Mined));
    assert_eq!(watcher.forged_merkle_blocks(), 0);
}
