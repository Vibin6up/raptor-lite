//! P3-A4-3 — scanner core over in-memory [`rl_spv::scan::ScanPeer`]s
//! (PLAN §5.8). Covers: happy path, forged PMT → ban + refetch, withheld
//! tx → re-request (and double withhold), and resume from a height.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use rand::SeedableRng;
use rand::rngs::StdRng;

use rl_p2p::MerkleBlock;
use rl_p2p::pmt::PartialMerkleTree as WirePmt;
use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{Decoder, Encoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::merkle::{PartialMerkleTree, merkle_root};
use rl_primitives::tx::{OutPoint, RawTx};
use rl_primitives::{Decodable, Encodable};

use rl_spv::bloom::BloomFilter;
use rl_spv::bloom::policy::WatchSet;
use rl_spv::scan::{BAN_DURATION_SECS, BATCH_SIZE, ScanEvent, ScanMessage, ScanPeer, VecSink};

/// Unix clock used by the tests.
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

/// One test block: `2` transactions, a valid merkle root, a distinct
/// header.
struct Block {
    /// The stored (verified) header.
    header: BlockHeader,
    /// The block's transactions.
    txs: Vec<RawTx>,
    /// Txids of `txs`.
    ids: Vec<Hash256>,
}

fn build_chain(n: u64) -> Vec<Block> {
    let mut prev = Hash256::ZERO;
    let mut blocks = Vec::with_capacity(n as usize);
    for h in 0..n {
        let txs: Vec<RawTx> = (0..2u32).map(|i| make_tx((h as u32) * 1000 + i)).collect();
        let ids: Vec<Hash256> = txs.iter().map(|t| t.txid()).collect();
        let header = BlockHeader {
            version: 3,
            prev_block: prev,
            merkle_root: merkle_root(&ids),
            time: NOW + h as u32,
            bits: 0x1d00_ffff,
            nonce: h as u32,
        };
        prev = header.hash();
        blocks.push(Block { header, txs, ids });
    }
    blocks
}

fn mem_headers(blocks: &[Block]) -> rl_spv::scan::MemoryHeaders {
    let mut m = rl_spv::scan::MemoryHeaders::new();
    for b in blocks {
        m.push(b.header);
    }
    m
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

/// A BIP37 merkleblock for `block` whose PMT matches exactly the tx
/// indexes in `matched` (wire: header + PMT only, per Core `CMerkleBlock`).
fn merkleblock(block: &Block, matched: &[usize]) -> MerkleBlock {
    let mask: Vec<bool> = block
        .ids
        .iter()
        .enumerate()
        .map(|(i, _)| matched.contains(&i))
        .collect();
    let pmt = PartialMerkleTree::build(&block.ids, &mask);
    MerkleBlock {
        header: header_bytes(&block.header),
        mtree: to_wire(&pmt),
    }
}

/// Match (first tx) only at `target`, otherwise match nothing — a
/// `&'static [usize]` so call sites avoid array-type mismatches.
fn matched_at(h: u64, target: u64) -> &'static [usize] {
    if h == target { &[0] } else { &[] }
}

/// Forge a PMT: corrupt the first stored hash (or the count if none).
fn corrupt(m: MerkleBlock) -> MerkleBlock {
    let mut m = m;
    if let Some(h) = m.mtree.hashes.first() {
        let mut b = *h.as_bytes();
        b[0] ^= 0xff;
        m.mtree.hashes[0] = Hash256::from_stored(b);
    } else {
        m.mtree.total_transactions += 1;
    }
    m
}

/// The wallet's watch set for these tests.
fn watch_set() -> WatchSet {
    WatchSet {
        hash160s: vec![
            Hash160::from_stored([1u8; 20]),
            Hash160::from_stored([2u8; 20]),
        ],
        outpoints: vec![OutPoint {
            txid: Hash256::from_stored([7u8; 32]),
            vout: 0,
        }],
    }
}

// --------------------------------------------------------------------
// In-memory scan peer
// --------------------------------------------------------------------

/// Recorded peer behaviour (observable from the test).
#[derive(Clone, Debug, Default)]
struct PeerLog {
    /// Every filterload received (bytes of each `BloomFilter`).
    filters: Vec<Vec<u8>>,
    /// Every filtered-block request (height batches).
    requested: Vec<Vec<u64>>,
    /// Every txid re-request.
    requested_txs: Vec<Vec<Hash256>>,
    /// Every `filteradd` element (outpoint wire bytes).
    added: Vec<Vec<u8>>,
}

/// An in-memory [`ScanPeer`] with a scripted message queue.
struct MemPeer {
    log: Arc<Mutex<PeerLog>>,
    queue: std::collections::VecDeque<ScanMessage>,
}

impl MemPeer {
    fn new() -> (Self, Arc<Mutex<PeerLog>>) {
        let log = Arc::new(Mutex::new(PeerLog::default()));
        (
            Self {
                log: log.clone(),
                queue: std::collections::VecDeque::new(),
            },
            log,
        )
    }

    fn enqueue(&mut self, msg: ScanMessage) {
        self.queue.push_back(msg);
    }
}

impl ScanPeer for MemPeer {
    fn load_filter(&mut self, filter: &BloomFilter) -> Result<(), rl_spv::scan::PeerError> {
        self.log.lock().unwrap().filters.push(filter.to_bytes());
        Ok(())
    }

    fn request_filtered_blocks(&mut self, heights: &[u64]) -> Result<(), rl_spv::scan::PeerError> {
        self.log.lock().unwrap().requested.push(heights.to_vec());
        Ok(())
    }

    fn request_txs(&mut self, txids: &[Hash256]) -> Result<(), rl_spv::scan::PeerError> {
        self.log.lock().unwrap().requested_txs.push(txids.to_vec());
        Ok(())
    }

    fn add_elements(&mut self, items: &[Vec<u8>]) -> Result<(), rl_spv::scan::PeerError> {
        self.log.lock().unwrap().added.extend_from_slice(items);
        Ok(())
    }

    fn next_message(&mut self) -> Option<ScanMessage> {
        self.queue.pop_front()
    }

    /// The scripted queue IS the peer's whole future: drained means it
    /// will never send again (a scripted death mid-range retires it into
    /// the survivors exactly like a dead session).
    fn exhausted(&self) -> bool {
        self.queue.is_empty()
    }
}

fn heights(range: std::ops::Range<u64>) -> Vec<u64> {
    range.collect()
}

// --------------------------------------------------------------------
// Tests
// --------------------------------------------------------------------

/// Happy path: two peers cover a small range; each PMT match yields the
/// tx; progress per height; Done last.
#[test]
fn happy_path_two_peers() {
    let blocks = build_chain(7);
    let t20 = blocks[2].txs[0].clone();
    let t51 = blocks[5].txs[1].clone();

    let (a, alog) = MemPeer::new();
    let (b, blog) = MemPeer::new();
    let (mut a, mut b) = (a, b);

    // A lists the first tx of block 2; B lists the second tx of block 5.
    for h in 0..7u64 {
        let matched: &[usize] = if h == 2 { &[0] } else { &[] };
        a.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            matched,
        )));
        if h == 2 {
            a.enqueue(ScanMessage::Tx(t20.clone()));
        }
        let bmatch: &[usize] = if h == 5 { &[1] } else { &[] };
        b.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            bmatch,
        )));
    }
    b.enqueue(ScanMessage::Tx(t51.clone()));

    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b)],
        watch_set(),
        StdRng::seed_from_u64(1),
        Box::new(|| NOW),
        0,
    )
    .unwrap();

    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();

    // Progress over every height, exactly once each.
    let progress: BTreeSet<u64> = sink
        .0
        .iter()
        .filter_map(|e| match e {
            ScanEvent::Progress { height } => Some(*height),
            _ => None,
        })
        .collect();
    assert_eq!(progress, (0..7).collect::<BTreeSet<_>>());

    // Exactly the two matched txs, with their stored block hashes.
    let txs: Vec<_> = sink
        .0
        .iter()
        .filter_map(|e| match e {
            ScanEvent::Tx {
                tx,
                height,
                block_hash,
            } => Some((tx.clone(), *height, *block_hash)),
            _ => None,
        })
        .collect();
    assert_eq!(txs.len(), 2);
    assert_eq!(txs[0].0, t20);
    assert_eq!(txs[0].1, 2);
    assert_eq!(txs[0].2, blocks[2].header.hash());
    assert_eq!(txs[1].0, t51);
    assert_eq!(txs[1].1, 5);
    assert_eq!(txs[1].2, blocks[5].header.hash());

    // Done is the last event.
    assert!(matches!(sink.0.last(), Some(ScanEvent::Done)));

    // Both peers got one batch of the whole 7-height range, and the
    // initial filters differ (fresh nTweak + distinct shares).
    assert_eq!(alog.lock().unwrap().requested, vec![heights(0..7)]);
    assert_eq!(blog.lock().unwrap().requested, vec![heights(0..7)]);
    assert_eq!(alog.lock().unwrap().filters.len(), 1);
    assert_eq!(blog.lock().unwrap().filters.len(), 1);
    assert_ne!(
        alog.lock().unwrap().filters[0],
        blog.lock().unwrap().filters[0]
    );
    assert!(!alog.lock().unwrap().filters[0].is_empty());
    assert!(scanner.is_done());
}

/// A peer forging a PMT is banned for 24 h; its range moves to the
/// survivors under a fresh load and the scan still completes.
#[test]
fn forged_pmt_bans_peer_and_refetches() {
    let n = 2200u64;
    let blocks = build_chain(n);
    let t100 = blocks[100].txs[0].clone();

    let (a, alog) = MemPeer::new();
    let (b, blog) = MemPeer::new();
    let (c, clog) = MemPeer::new();
    let (mut a, mut b, mut c) = (a, b, c);

    // A: 50 good blocks, then a forged merkleblock (corrupt PMT hash).
    for h in 0..50u64 {
        a.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
    }
    a.enqueue(ScanMessage::MerkleBlock(corrupt(merkleblock(
        &blocks[50],
        &[],
    ))));

    // B: every block; lists t(100,0) at height 100 and delivers it.
    for h in 0..n {
        b.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            matched_at(h, 100),
        )));
        if h == 100 {
            b.enqueue(ScanMessage::Tx(t100.clone()));
        }
    }

    // C: every block, no matches.
    for h in 0..n {
        c.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
    }

    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b), Box::new(c)],
        watch_set(),
        StdRng::seed_from_u64(2),
        Box::new(|| NOW),
        0,
    )
    .unwrap();

    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();

    // The forger is banned for exactly 24 h.
    assert_eq!(scanner.banned_until(0), Some(NOW + BAN_DURATION_SECS));
    assert_eq!(scanner.banned_until(1), None);
    assert_eq!(scanner.banned_until(2), None);

    // The scan still covered everything, including the tx the survivor
    // listed after the ban.
    let progress: BTreeSet<u64> = sink
        .0
        .iter()
        .filter_map(|e| match e {
            ScanEvent::Progress { height } => Some(*height),
            _ => None,
        })
        .collect();
    assert_eq!(progress, (0..n).collect::<BTreeSet<_>>());
    let txs: Vec<_> = sink
        .0
        .iter()
        .filter_map(|e| match e {
            ScanEvent::Tx {
                tx,
                height,
                block_hash,
            } => Some((tx.clone(), *height, *block_hash)),
            _ => None,
        })
        .collect();
    assert_eq!(txs.len(), 1);
    assert_eq!(txs[0].0, t100);
    assert_eq!(txs[0].1, 100);
    assert_eq!(txs[0].2, blocks[100].header.hash());
    assert!(scanner.withheld().is_empty());
    assert!(matches!(sink.0.last(), Some(ScanEvent::Done)));

    // The banned peer got no reload and no further requests; each
    // survivor got the ban's fresh load (a new nTweak) plus the periodic
    // reloads every 500 scanned blocks — the ban moved A's range onto
    // them.
    let al = alog.lock().unwrap();
    assert_eq!(al.filters.len(), 1);
    assert_eq!(al.requested.len(), 4); // initial batches only
    assert!(al.requested_txs.is_empty());
    let bl = blog.lock().unwrap();
    let cl = clog.lock().unwrap();
    assert!(
        bl.filters.len() >= 2,
        "ban must trigger a fresh load on survivors"
    );
    assert_eq!(cl.filters.len(), bl.filters.len());
    for w in bl.filters.windows(2) {
        assert_ne!(w[0], w[1], "every load uses a fresh nTweak/partition");
    }
    // Each survivor keeps its initial window (batches 0..3) and tops it
    // up with batch 4 once its oldest slot frees — every batch is
    // requested exactly once per peer, no duplicates.
    let expected: Vec<Vec<u64>> = (0..5)
        .map(|b| heights(b * 500..(b * 500 + 500).min(n)))
        .collect();
    assert_eq!(
        bl.requested.len(),
        expected.len(),
        "B request count: got {:?} want {:?}",
        bl.requested
            .iter()
            .map(|v| (v.first().copied(), v.last().copied()))
            .collect::<Vec<_>>(),
        expected
            .iter()
            .map(|v| (v.first().copied(), v.last().copied()))
            .collect::<Vec<_>>()
    );
    for (i, (got, exp)) in bl.requested.iter().zip(expected.iter()).enumerate() {
        assert_eq!(got, exp, "B batch {i}");
    }
    assert_eq!(cl.requested, expected);
    assert!(bl.requested_txs.is_empty());
    assert_eq!(bl.requested[0].len(), BATCH_SIZE as usize);
}

/// A matched tx a peer never delivers is re-requested from another peer.
#[test]
fn withheld_tx_is_rerequested() {
    let blocks = build_chain(5);
    let t20 = blocks[2].txs[0].clone();

    let (a, _alog) = MemPeer::new();
    let (b, blog) = MemPeer::new();
    let (mut a, mut b) = (a, b);

    // A lists t20 but never sends it; B delivers it on re-request.
    for h in 0..5u64 {
        a.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            matched_at(h, 2),
        )));
        b.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
    }
    b.enqueue(ScanMessage::Tx(t20.clone()));

    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b)],
        watch_set(),
        StdRng::seed_from_u64(3),
        Box::new(|| NOW),
        0,
    )
    .unwrap();

    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();

    // The re-request went to the other peer for exactly that txid.
    assert_eq!(blog.lock().unwrap().requested_txs, vec![vec![t20.txid()]]);

    // The tx arrived; the height completed; nothing withheld.
    let txs: Vec<_> = sink
        .0
        .iter()
        .filter_map(|e| match e {
            ScanEvent::Tx { tx, height, .. } => Some((tx.clone(), *height)),
            _ => None,
        })
        .collect();
    assert_eq!(txs, vec![(t20.clone(), 2)]);
    assert!(scanner.withheld().is_empty());
    assert!(scanner.banned_until(0).is_none());
    assert!(scanner.banned_until(1).is_none());
    assert!(matches!(sink.0.last(), Some(ScanEvent::Done)));
}

/// If the second peer also withholds the tx, it is recorded withheld and
/// the scan still completes.
#[test]
fn double_withhold_is_recorded() {
    let blocks = build_chain(5);
    let t20 = blocks[2].txs[0].clone();

    let (a, _alog) = MemPeer::new();
    let (b, blog) = MemPeer::new();
    let (mut a, mut b) = (a, b);

    // A lists t20, never delivers; B never delivers either.
    for h in 0..5u64 {
        a.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            matched_at(h, 2),
        )));
        b.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
    }

    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b)],
        watch_set(),
        StdRng::seed_from_u64(4),
        Box::new(|| NOW),
        0,
    )
    .unwrap();

    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();

    // One re-request was made; the miss landed in `withheld` with its
    // height — input for the missing-tx defence (later card).
    assert_eq!(blog.lock().unwrap().requested_txs, vec![vec![t20.txid()]]);
    assert_eq!(scanner.withheld(), &[(t20.txid(), 2)]);

    // The height still counts as scanned (the tx is accounted for).
    let progress: BTreeSet<u64> = sink
        .0
        .iter()
        .filter_map(|e| match e {
            ScanEvent::Progress { height } => Some(*height),
            _ => None,
        })
        .collect();
    assert_eq!(progress, (0..5).collect::<BTreeSet<_>>());
    assert!(matches!(sink.0.last(), Some(ScanEvent::Done)));
}

/// A scan resumes from a height: a fresh scanner at `start` covers only
/// `[start ..= tip]`.
#[test]
fn scan_resumes_from_height() {
    let blocks = build_chain(10);

    // First scan: the whole range.
    let (a, _alog) = MemPeer::new();
    let (b, _blog) = MemPeer::new();
    let (mut a, mut b) = (a, b);
    for h in 0..10u64 {
        a.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
        b.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
    }
    let mut first = rl_spv::scan::Scanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b)],
        watch_set(),
        StdRng::seed_from_u64(5),
        Box::new(|| NOW),
        0,
    )
    .unwrap();
    let mut sink1 = VecSink::default();
    first.run(&mut sink1).unwrap();
    assert_eq!(first.progress(), &(0..10).collect::<BTreeSet<_>>());
    assert!(matches!(sink1.0.last(), Some(ScanEvent::Done)));

    // Resume at height 5: only 5..10 is requested and reported.
    let (a2, a2log) = MemPeer::new();
    let (b2, _b2log) = MemPeer::new();
    let (mut a2, mut b2) = (a2, b2);
    for h in 5..10u64 {
        a2.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
        b2.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
    }
    let mut second = rl_spv::scan::Scanner::new(
        mem_headers(&blocks),
        vec![Box::new(a2), Box::new(b2)],
        watch_set(),
        StdRng::seed_from_u64(6),
        Box::new(|| NOW),
        5,
    )
    .unwrap();
    let mut sink2 = VecSink::default();
    second.run(&mut sink2).unwrap();
    assert_eq!(second.progress(), &(5..10).collect::<BTreeSet<_>>());
    assert_eq!(a2log.lock().unwrap().requested, vec![heights(5..10)]);
    assert!(matches!(sink2.0.last(), Some(ScanEvent::Done)));
}

/// A dead peer that still owes confirmations is retired WITHOUT the 24 h
/// ban: its unfinished range is re-partitioned across the two survivors,
/// and the scan completes. A session death is not misbehaviour.
#[test]
fn dead_peer_repartitions_across_two_survivors() {
    let blocks = build_chain(7);

    let (a, alog) = MemPeer::new();
    let (b, blog) = MemPeer::new();
    let (c, clog) = MemPeer::new();
    let (mut a, mut b, mut c) = (a, b, c);

    // A "dies" after its first two merkleblocks: the queue simply ends
    // mid-range (exhausted while heights are still unconfirmed).
    for h in 0..2u64 {
        a.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
    }
    // B and C cover the whole range.
    for h in 0..7u64 {
        b.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
        c.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
    }

    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b), Box::new(c)],
        watch_set(),
        StdRng::seed_from_u64(7),
        Box::new(|| NOW),
        0,
    )
    .unwrap();

    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();

    // The scan still covered everything.
    let progress: BTreeSet<u64> = sink
        .0
        .iter()
        .filter_map(|e| match e {
            ScanEvent::Progress { height } => Some(*height),
            _ => None,
        })
        .collect();
    assert_eq!(progress, (0..7).collect::<BTreeSet<_>>());
    assert!(matches!(sink.0.last(), Some(ScanEvent::Done)));

    // Death is not misbehaviour: no ban.
    assert!(scanner.banned_until(0).is_none());
    assert!(scanner.withheld().is_empty());

    // The dead peer got no reload; each survivor got the retire's fresh
    // load (a new partition, fresh nTweak) on top of the initial one.
    assert_eq!(alog.lock().unwrap().filters.len(), 1);
    assert_eq!(blog.lock().unwrap().filters.len(), 2);
    assert_eq!(clog.lock().unwrap().filters.len(), 2);
    let blog_filters = blog.lock().unwrap().filters.clone();
    assert_ne!(
        blog_filters[0], blog_filters[1],
        "the retire re-partitions with a fresh nTweak"
    );
    assert!(scanner.is_done());
}

/// Of two peers, one dies mid-range: only one live peer remains, which
/// would hold the wallet's whole element set, so the scan stops with the
/// typed too-few-peers error (progress intact — the caller reconnects).
#[test]
fn dead_peer_of_two_returns_typed_error() {
    let blocks = build_chain(7);

    let (a, _) = MemPeer::new();
    let (b, _) = MemPeer::new();
    let (mut a, mut b) = (a, b);

    // A "dies" after its first three merkleblocks.
    for h in 0..3u64 {
        a.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
    }
    for h in 0..7u64 {
        b.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
    }

    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b)],
        watch_set(),
        StdRng::seed_from_u64(8),
        Box::new(|| NOW),
        0,
    )
    .unwrap();

    let mut sink = VecSink::default();
    let err = scanner.run(&mut sink).unwrap_err();

    // The typed error, naming the dead peer and the survivors left.
    assert_eq!(
        err,
        rl_spv::scan::ScanError::TooFewPeersAfterDeath {
            peer: 0,
            have: 1,
            min: 2,
            reason: String::new()
        }
    );

    // Progress intact: the heights both peers confirmed before the death
    // are done; nothing is banned; no Done event.
    assert_eq!(scanner.progress(), &(0..3).collect::<BTreeSet<_>>());
    assert!(scanner.banned_until(0).is_none());
    assert!(scanner.banned_until(1).is_none());
    assert!(!sink.0.iter().any(|e| matches!(e, ScanEvent::Done)));
}

/// An unsolicited tx (no verified PMT match) is relay noise: it is
/// dropped and counted — never delivered, and it does not ban the peer.
#[test]
fn unsolicited_tx_is_dropped_not_banned() {
    let blocks = build_chain(5);

    let (a, _) = MemPeer::new();
    let (b, _) = MemPeer::new();
    let (mut a, mut b) = (a, b);

    // Both peers confirm every height with no matches; A also relays an
    // unsolicited tx mid-scan (the initial-broadcast burst a fresh peer
    // gets from the nodes) — it must arrive while the scan is still
    // active, so it sits mid-queue, not at the tail.
    for h in [0u64, 1, 2] {
        a.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
        b.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
    }
    a.enqueue(ScanMessage::Tx(make_tx(42)));
    for h in [3u64, 4] {
        a.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
        b.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
    }

    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b)],
        watch_set(),
        StdRng::seed_from_u64(9),
        Box::new(|| NOW),
        0,
    )
    .unwrap();

    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();

    // Neither banned nor delivered; counted exactly once.
    assert!(scanner.banned_until(0).is_none());
    assert!(scanner.banned_until(1).is_none());
    assert!(!sink.0.iter().any(|e| matches!(e, ScanEvent::Tx { .. })));
    assert_eq!(scanner.unsolicited_txs(), 1);

    // The scan itself completed.
    assert_eq!(scanner.progress(), &(0..5).collect::<BTreeSet<_>>());
    assert!(matches!(sink.0.last(), Some(ScanEvent::Done)));
}

/// Constructor edges: peer-count bounds, empty watch set, no headers.
#[test]
fn constructor_edges() {
    let blocks = build_chain(3);

    let (a, _) = MemPeer::new();
    assert!(matches!(
        rl_spv::scan::Scanner::new(
            mem_headers(&blocks),
            vec![Box::new(a)],
            watch_set(),
            StdRng::seed_from_u64(1),
            Box::new(|| NOW),
            0,
        ),
        Err(rl_spv::scan::ScanError::TooFewPeers { have: 1, min: 2 })
    ));

    let (a, _) = MemPeer::new();
    let (b, _) = MemPeer::new();
    let (c, _) = MemPeer::new();
    let (d, _) = MemPeer::new();
    let (e, _) = MemPeer::new();
    assert!(matches!(
        rl_spv::scan::Scanner::new(
            mem_headers(&blocks),
            vec![
                Box::new(a),
                Box::new(b),
                Box::new(c),
                Box::new(d),
                Box::new(e)
            ],
            watch_set(),
            StdRng::seed_from_u64(1),
            Box::new(|| NOW),
            0,
        ),
        Err(rl_spv::scan::ScanError::TooManyPeers { have: 5, max: 4 })
    ));

    let (a, _) = MemPeer::new();
    let (b, _) = MemPeer::new();
    assert!(matches!(
        rl_spv::scan::Scanner::new(
            mem_headers(&blocks),
            vec![Box::new(a), Box::new(b)],
            WatchSet {
                hash160s: Vec::new(),
                outpoints: Vec::new()
            },
            StdRng::seed_from_u64(1),
            Box::new(|| NOW),
            0,
        ),
        Err(rl_spv::scan::ScanError::EmptyWatchSet)
    ));

    let (a, _) = MemPeer::new();
    let (b, _) = MemPeer::new();
    assert!(matches!(
        rl_spv::scan::Scanner::new(
            mem_headers(&blocks),
            vec![Box::new(a), Box::new(b)],
            watch_set(),
            StdRng::seed_from_u64(1),
            Box::new(|| NOW),
            10,
        ),
        Err(rl_spv::scan::ScanError::NoHeaders { start: 10 })
    ));

    let (a, _) = MemPeer::new();
    let (b, _) = MemPeer::new();
    assert!(matches!(
        rl_spv::scan::Scanner::new(
            rl_spv::scan::MemoryHeaders::new(),
            vec![Box::new(a), Box::new(b)],
            watch_set(),
            StdRng::seed_from_u64(1),
            Box::new(|| NOW),
            0,
        ),
        Err(rl_spv::scan::ScanError::NoHeaders { start: 0 })
    ));
}
