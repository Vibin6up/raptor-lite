//! P3-A4-3 — scanner core over in-memory [`rl_spv::scan::ScanPeer`]s
//! (PLAN §5.8). Covers: happy path, forged PMT → ban + refetch, withheld
//! tx → re-request (and double withhold), and resume from a height.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rand::SeedableRng;
use rand::rngs::StdRng;

use rl_p2p::MerkleBlock;
use rl_p2p::peer::manager::BadData;
use rl_p2p::pmt::PartialMerkleTree as WirePmt;
use rl_p2p::{Inv, InvType};
use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{Decoder, Encoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::merkle::{PartialMerkleTree, merkle_root};
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut};
use rl_primitives::{Decodable, Encodable};

use rl_spv::bloom::BloomFilter;
use rl_spv::bloom::policy::WatchSet;
use rl_spv::scan::scanner::ScanControl;
use rl_spv::scan::{
    BAN_DURATION_SECS, BATCH_SIZE, ScanEvent, ScanMessage, ScanPeer, ScanSink, VecSink,
};
// P4-A2-3 (Fable F24): fixed partition key for this suite — any 32 bytes
// work; the tests exercise stability of the split, not secrecy of the key.
const PART_KEY: [u8; 32] = [7u8; 32];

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
#[derive(Clone)]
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
        keyed: Default::default(),
        pubkeys: Vec::new(),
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
    /// Whether the scanner disconnected the session (PLAN §5.3
    /// retirement).
    disconnected: bool,
}

/// An in-memory [`ScanPeer`] with a scripted message queue.
struct MemPeer {
    log: Arc<Mutex<PeerLog>>,
    queue: std::collections::VecDeque<ScanMessage>,
    /// Set by `disconnect` (PLAN §5.3 retirement): the session is gone —
    /// nothing more is delivered, like a closed socket.
    dead: bool,
}

impl MemPeer {
    fn new() -> (Self, Arc<Mutex<PeerLog>>) {
        let log = Arc::new(Mutex::new(PeerLog::default()));
        (
            Self {
                log: log.clone(),
                queue: std::collections::VecDeque::new(),
                dead: false,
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
        if self.dead {
            return None; // the socket is closed — nothing more arrives
        }
        self.queue.pop_front()
    }

    /// A disconnected session is dead; otherwise the scripted queue IS
    /// the peer's whole future: drained means it will never send again
    /// (a scripted death mid-range retires it into the survivors exactly
    /// like a dead session).
    fn exhausted(&self) -> bool {
        self.dead || self.queue.is_empty()
    }

    fn disconnect(&mut self) {
        self.dead = true;
        self.log.lock().unwrap().disconnected = true;
    }
}

/// An in-memory [`ScanPeer`] that never delivers from its own queue: its
/// merkleblocks arrive through the session's shared inbox (the scripted
/// equivalent of a TCP worker thread — `spawn_feeders`). A silent poll
/// is an in-flight round-trip, not the end of the peer's life, so it is
/// never `exhausted` for the session's lifetime (unlike [`MemPeer`],
/// whose drained queue IS its whole future) — the scanner keeps polling
/// instead of stalling on the first quiet round.
struct InboxPeer {
    log: Arc<Mutex<PeerLog>>,
}

impl InboxPeer {
    fn new() -> (Self, Arc<Mutex<PeerLog>>) {
        let log = Arc::new(Mutex::new(PeerLog::default()));
        (Self { log: log.clone() }, log)
    }
}

impl ScanPeer for InboxPeer {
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
        None // everything arrives through the shared inbox
    }

    fn exhausted(&self) -> bool {
        false // an open socket: silence is a round-trip in flight
    }
}

/// Whether the session is gone (set by [`MemPeer::disconnect`]).
impl MemPeer {
    fn is_dead(&self) -> bool {
        self.dead
    }
}

/// A [`MemPeer`] whose session stays alive once the scripted queue
/// drains (like an idle TCP socket: only a dead session exhausts — a
/// drained queue is an in-flight round-trip, not a death). The stall
/// tests need such survivors: a scripted peer whose queue merely ends
/// would be retired as dead before the 10 s rule gets to say anything.
struct LivePeer(MemPeer);

impl LivePeer {
    fn enqueue(&mut self, msg: ScanMessage) {
        self.0.enqueue(msg);
    }
}

impl ScanPeer for LivePeer {
    fn load_filter(&mut self, filter: &BloomFilter) -> Result<(), rl_spv::scan::PeerError> {
        self.0.load_filter(filter)
    }

    fn request_filtered_blocks(&mut self, heights: &[u64]) -> Result<(), rl_spv::scan::PeerError> {
        self.0.request_filtered_blocks(heights)
    }

    fn request_txs(&mut self, txids: &[Hash256]) -> Result<(), rl_spv::scan::PeerError> {
        self.0.request_txs(txids)
    }

    fn add_elements(&mut self, items: &[Vec<u8>]) -> Result<(), rl_spv::scan::PeerError> {
        self.0.add_elements(items)
    }

    fn next_message(&mut self) -> Option<ScanMessage> {
        self.0.next_message()
    }

    /// An idle socket is not dead — a silent round is an in-flight
    /// round-trip (PLAN §5.3 measures stalls in seconds, not polls).
    fn exhausted(&self) -> bool {
        self.0.is_dead()
    }

    fn disconnect(&mut self) {
        self.0.disconnect();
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
        PART_KEY,
        StdRng::seed_from_u64(1),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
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
                ..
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

/// P4-A2-4: each `LoadTrace` records the bytes ACTUALLY SENT for that
/// `filterload` (what the peer received on the wire — cs-prefixed data +
/// nHashFuncs + nTweak + nFlags, NOT just the raw filter bits), the real
/// / decoy element split, and the scanner attributes every delivered tx
/// to the peer that matched its filter first (`delivered_peer`, for the
/// probe's false-positive attribution).
#[test]
fn load_trace_records_wire_bytes_and_delivered_peer() {
    let blocks = build_chain(7);
    let t20 = blocks[2].txs[0].clone();
    let t51 = blocks[5].txs[1].clone();

    let (a, alog) = MemPeer::new();
    let (b, blog) = MemPeer::new();
    let (mut a, mut b) = (a, b);

    // A matches block 2's first tx, B matches block 5's second.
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

    let watch = watch_set();
    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b)],
        watch.clone(),
        PART_KEY,
        StdRng::seed_from_u64(1),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
    )
    .unwrap();

    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();

    let traces = scanner.load_traces();
    // No reconnects in this scan: exactly one load per peer.
    let mut by_peer: std::collections::HashMap<usize, Vec<&rl_spv::scan::scanner::LoadTrace>> =
        std::collections::HashMap::new();
    for t in traces {
        by_peer.entry(t.peer).or_default().push(t);
    }
    for (k, ts) in &by_peer {
        assert_eq!(ts.len(), 1, "peer {k}: no reconnects ⇒ one load");
        let t = &ts[0];
        // The recorded bytes are what the peer actually received.
        let wire = if *k == 0 {
            alog.lock().unwrap().filters.clone()
        } else {
            blog.lock().unwrap().filters.clone()
        };
        assert_eq!(wire.len(), 1);
        assert_eq!(
            t.bytes as usize,
            wire[0].len(),
            "trace.bytes must be the full wire payload the peer received"
        );
        // The payload's trailing 9 bytes are nHashFuncs + nTweak + nFlags
        // — the trace's nHashFuncs must match what went out, and the
        // payload must carry the filter data, not just those trailers.
        let hfs = u32::from_le_bytes(
            wire[0][wire[0].len() - 9..wire[0].len() - 5]
                .try_into()
                .unwrap(),
        );
        assert_eq!(hfs, t.n_hash_funcs, "trace nHashFuncs vs wire payload");
        assert!(t.bytes as usize >= 10 + t.elements as usize / 2);
        assert_eq!(t.elements, t.real_elements + t.decoys);
    }
    // Every real element sits in exactly one peer's share.
    let total_real: u32 = traces.iter().map(|t| t.real_elements).sum();
    assert_eq!(
        total_real as usize,
        watch.hash160s.len() + watch.outpoints.len()
    );

    // FP attribution: each tx maps to the peer whose filter matched it
    // FIRST; unknown txids map to nothing.
    assert_eq!(scanner.delivered_peer(&t20.txid()), Some(0));
    assert_eq!(scanner.delivered_peer(&t51.txid()), Some(1));
    assert_eq!(scanner.delivered_peer(&Hash256::ZERO), None);
}

/// A peer forging a PMT is banned for 24 h; its range moves to the
/// survivors under a fresh load and the scan still completes.
#[test]
fn forged_pmt_bans_peer_and_refetches() {
    let n = 2200u64;
    let (watch, blocks, paid) = paid_chain(n, 1, &[100]);

    let (mut a, alog) = MemPeer::new();
    // B and C answer what they are asked, as nodes do.
    let (b, blog) = FilterPeer::new(blocks.clone());
    let (c, clog) = FilterPeer::new(blocks.clone());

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

    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b), Box::new(c)],
        watch,
        PART_KEY,
        StdRng::seed_from_u64(2),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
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
                ..
            } => Some((tx.clone(), *height, *block_hash)),
            _ => None,
        })
        .collect();
    assert_eq!(txs.len(), 1);
    assert_eq!(txs[0].0.txid(), paid[0]);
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
    // Each survivor is asked for its initial window (batches 0..3), then
    // after the ban for what is unfinished of it (the 50 heights A
    // confirmed are done), under the new filters, and then for batch 4;
    // the defence and the audit follow.
    let mut expected: Vec<Vec<u64>> = (0..4).map(|b| heights(b * 500..b * 500 + 500)).collect();
    expected.push(heights(50..500));
    expected.extend((1..4).map(|b| heights(b * 500..b * 500 + 500)));
    expected.push(heights(2000..n));
    assert_eq!(bl.requested[..9], expected);
    assert_eq!(cl.requested[..9], expected);
    assert!(bl.requested_txs.is_empty());
    assert_eq!(bl.requested[0].len(), BATCH_SIZE as usize);
}

/// P3-H7 (F22): the forged-PMT ban carries its reason — `Scanner::bans`
/// is what the LiveScan reports (endpoint-mapped) so the caller
/// persists it in the address book. The in-process ban alone dies with
/// the process; the same peer would serve the next run.
#[test]
fn forged_pmt_ban_carries_its_reason() {
    let n = 10u64;
    let blocks = build_chain(n);

    let (a, _alog) = MemPeer::new();
    let (b, _blog) = FilterPeer::new(blocks.clone());
    let (c, _clog) = FilterPeer::new(blocks.clone());
    let mut a = a;

    // A: five good blocks, then a forged merkleblock (corrupt PMT hash).
    for h in 0..5u64 {
        a.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
    }
    a.enqueue(ScanMessage::MerkleBlock(corrupt(merkleblock(
        &blocks[5],
        &[],
    ))));

    // B and C answer what they are asked, as nodes do.

    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b), Box::new(c)],
        watch_set(),
        PART_KEY,
        StdRng::seed_from_u64(9),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
    )
    .unwrap();

    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();

    // Exactly the forger is banned, for an invalid PMT.
    assert_eq!(
        scanner.bans().collect::<Vec<_>>(),
        vec![(0, BadData::InvalidPmt)]
    );
    assert_eq!(scanner.banned_until(0), Some(NOW + BAN_DURATION_SECS));
    assert_eq!(scanner.banned_until(1), None);
    assert_eq!(scanner.banned_until(2), None);

    // The scan still covered everything and finished (the survivors
    // carried the forger's re-partitioned share).
    let progress: BTreeSet<u64> = sink
        .0
        .iter()
        .filter_map(|e| match e {
            ScanEvent::Progress { height } => Some(*height),
            _ => None,
        })
        .collect();
    assert_eq!(progress, (0..n).collect::<BTreeSet<_>>());
    assert!(scanner.withheld().is_empty());
    assert!(matches!(sink.0.last(), Some(ScanEvent::Done)));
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
        PART_KEY,
        StdRng::seed_from_u64(3),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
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
        PART_KEY,
        StdRng::seed_from_u64(4),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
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
        PART_KEY,
        StdRng::seed_from_u64(5),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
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
        PART_KEY,
        StdRng::seed_from_u64(6),
        Box::new(|| NOW),
        5,
        ScanControl::default(),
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
    let (b, blog) = FilterPeer::new(blocks.clone());
    let (c, clog) = FilterPeer::new(blocks.clone());
    let mut a = a;

    // A "dies" after its first two merkleblocks: the queue simply ends
    // mid-range (exhausted while heights are still unconfirmed).
    for h in 0..2u64 {
        a.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
    }
    // B and C answer what they are asked, as nodes do.

    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b), Box::new(c)],
        watch_set(),
        PART_KEY,
        StdRng::seed_from_u64(7),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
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
    // load (a new partition, fresh nTweak) on top of the initial one, then
    // the defence's and the audit's.
    assert_eq!(alog.lock().unwrap().filters.len(), 1);
    assert_eq!(blog.lock().unwrap().filters.len(), 4);
    assert_eq!(clog.lock().unwrap().filters.len(), 4);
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
        PART_KEY,
        StdRng::seed_from_u64(8),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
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
        PART_KEY,
        StdRng::seed_from_u64(9),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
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
            PART_KEY,
            StdRng::seed_from_u64(1),
            Box::new(|| NOW),
            0,
            ScanControl::default(),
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
            PART_KEY,
            StdRng::seed_from_u64(1),
            Box::new(|| NOW),
            0,
            ScanControl::default(),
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
                outpoints: Vec::new(),
                keyed: Default::default(),
                pubkeys: Vec::new(),
            },
            PART_KEY,
            StdRng::seed_from_u64(1),
            Box::new(|| NOW),
            0,
            ScanControl::default(),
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
            PART_KEY,
            StdRng::seed_from_u64(1),
            Box::new(|| NOW),
            10,
            ScanControl::default(),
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
            PART_KEY,
            StdRng::seed_from_u64(1),
            Box::new(|| NOW),
            0,
            ScanControl::default(),
        ),
        Err(rl_spv::scan::ScanError::NoHeaders { start: 0 })
    ));
}

// --------------------------------------------------------------------
// P3-A4-4C — second pass over minted outpoints
// --------------------------------------------------------------------

/// A bare P2PKH `scriptPubKey` for `h160` (25 bytes).
fn p2pkh_script(h160: &[u8; 20]) -> Vec<u8> {
    let mut s = vec![0x76, 0xa9, 0x14];
    s.extend_from_slice(h160);
    s.extend_from_slice(&[0x88, 0xac]);
    s
}

/// The BIP37 match Core applies to a block: an output P2PKH hash160 or
/// an input outpoint (36-byte wire form) is in the filter.
fn filter_matches(filter: &BloomFilter, tx: &RawTx) -> bool {
    for out in &tx.outputs {
        if rl_spv::scan::scanner::p2pkh_hash160(&out.script)
            .is_some_and(|h| filter.contains(h.as_bytes()))
        {
            return true;
        }
    }
    for inp in &tx.inputs {
        let mut e = Encoder::new();
        if inp.prev_out.encode(&mut e).is_ok() && filter.contains(&e.finish()) {
            return true;
        }
    }
    false
}

/// A stateful in-memory [`ScanPeer`] modelling the BIP37 timing gap
/// (P3-A4-4C): a requested block is matched against the filter this peer
/// holds *at request time* — the node filters the block when it receives
/// the `getdata`, so a coin that arrived after the request is never
/// re-filtered for that request — and the session stays alive between
/// passes (like an idle TCP socket: `exhausted` is always false, so a
/// drained queue is not a death).
struct FilterPeer {
    log: Arc<Mutex<PeerLog>>,
    chain: Vec<Block>,
    filter: Option<BloomFilter>,
    queue: std::collections::VecDeque<ScanMessage>,
}

impl FilterPeer {
    fn new(chain: Vec<Block>) -> (Self, Arc<Mutex<PeerLog>>) {
        let log = Arc::new(Mutex::new(PeerLog::default()));
        (
            Self {
                log: log.clone(),
                chain,
                filter: None,
                queue: std::collections::VecDeque::new(),
            },
            log,
        )
    }
}

impl ScanPeer for FilterPeer {
    fn load_filter(&mut self, filter: &BloomFilter) -> Result<(), rl_spv::scan::PeerError> {
        self.log.lock().unwrap().filters.push(filter.to_bytes());
        self.filter = Some(filter.clone());
        Ok(())
    }

    fn request_filtered_blocks(&mut self, heights: &[u64]) -> Result<(), rl_spv::scan::PeerError> {
        self.log.lock().unwrap().requested.push(heights.to_vec());
        for &h in heights {
            let block = &self.chain[h as usize];
            // Match against the filter held at this moment: a spend of a
            // coin minted after this request is invisible to this response.
            let matched: Vec<usize> = match &self.filter {
                Some(f) => block
                    .txs
                    .iter()
                    .enumerate()
                    .filter(|(_, tx)| filter_matches(f, tx))
                    .map(|(i, _)| i)
                    .collect(),
                None => Vec::new(),
            };
            self.queue
                .push_back(ScanMessage::MerkleBlock(merkleblock(block, &matched)));
            for i in &matched {
                self.queue.push_back(ScanMessage::Tx(block.txs[*i].clone()));
            }
        }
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

    /// A live socket stays open between passes; only a real disconnect
    /// (modelled by `dead`) ends the session.
    fn exhausted(&self) -> bool {
        false
    }
}

/// Build `n` blocks where height `h` carries `extras[h]` extra txs
/// (merkle roots and prev-links recomputed, so the chain verifies).
fn chain_with_extras(n: u64, extras: &[Vec<RawTx>]) -> Vec<Block> {
    assert_eq!(n as usize, extras.len());
    let mut prev = Hash256::ZERO;
    let mut blocks = Vec::with_capacity(n as usize);
    for (h, ex) in extras.iter().enumerate() {
        let mut txs: Vec<RawTx> = (0..2u32).map(|i| make_tx((h as u32) * 1000 + i)).collect();
        txs.extend_from_slice(ex);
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

/// Second pass (P3-A4-4C): funding pays the watched hash160 at h=3 and a
/// spend of it lands at h=4 — one batch covers both. Pass 1 finds the
/// funding (hash160 matches whatever the timing) but its filter cannot
/// match the spend, whose outpoint was only minted mid-scan; the minted
/// outpoint joins the `WatchSet`, and pass 2 rescans from the mint
/// height with a fresh filter that holds it. The sink sees each tx once
/// across both passes; `Done` fires once; progress events don't repeat.
#[test]
fn second_pass_finds_spend_missed_by_filter_timing() {
    let funding = RawTx {
        version: 3,
        tx_type: 0,
        inputs: Vec::new(),
        outputs: vec![TxOut {
            value: 1_000_000_000,
            script: p2pkh_script(&[1u8; 20]),
        }],
        nlocktime: 111,
        extra_payload: Vec::new(),
    };
    let spend = RawTx {
        version: 3,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: funding.txid(),
                vout: 0,
            },
            script_sig: Vec::new(),
            sequence: 0xffff_ffff,
        }],
        outputs: vec![TxOut {
            value: 990_000_000,
            script: p2pkh_script(&[9u8; 20]), // pays a non-watched address
        }],
        nlocktime: 222,
        extra_payload: Vec::new(),
    };
    let mut extras: Vec<Vec<RawTx>> = vec![Vec::new(); 8];
    extras[3].push(funding.clone());
    extras[4].push(spend.clone());
    // Deterministic: one fresh copy per owner (Block is not Clone).
    let header_blocks = chain_with_extras(8, &extras);

    let (a, alog) = FilterPeer::new(chain_with_extras(8, &extras));
    let (b, blog) = FilterPeer::new(chain_with_extras(8, &extras));
    let watch = WatchSet {
        hash160s: vec![Hash160::from_stored([1u8; 20])],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    };

    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&header_blocks),
        vec![Box::new(a), Box::new(b)],
        watch,
        PART_KEY,
        StdRng::seed_from_u64(7),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
    )
    .unwrap();
    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();
    // Each tx exactly once across both passes (the funding is re-matched
    // in pass 2 but must not be re-delivered).
    let txs: Vec<&RawTx> = sink
        .0
        .iter()
        .filter_map(|ev| match ev {
            ScanEvent::Tx { tx, .. } => Some(tx),
            _ => None,
        })
        .collect();
    assert_eq!(txs.len(), 2, "funding + spend, each once: {txs:?}");
    assert_eq!(
        txs.iter().filter(|t| **t == &funding).count(),
        1,
        "funding delivered once"
    );
    assert_eq!(
        txs.iter().filter(|t| **t == &spend).count(),
        1,
        "spend found in pass 2, delivered once"
    );
    assert!(
        sink.0.iter().any(|ev| match ev {
            ScanEvent::Tx {
                tx,
                height,
                block_hash: _,
                txid,
            } => {
                tx.txid() == spend.txid() && *txid == spend.txid() && *height == 4
            }
            _ => false,
        }),
        "spend at h=4"
    );

    // Progress events: pass 1's heights only — pass 2 is silent, no
    // backwards motion.
    let progresses: Vec<u64> = sink
        .0
        .iter()
        .filter_map(|ev| match ev {
            ScanEvent::Progress { height } => Some(*height),
            _ => None,
        })
        .collect();
    assert_eq!(progresses, (0..8).collect::<Vec<_>>());
    // Done fires exactly once, after the last pass.
    assert_eq!(
        sink.0
            .iter()
            .filter(|ev| matches!(ev, ScanEvent::Done))
            .count(),
        1
    );
    // Fresh filter on the live peers in pass 2; the missing-tx defence
    // then re-requests the window from EVERY live peer under a fresh
    // disjoint partition (P3-A4-12) — four loads each (pass 1 + pass 2
    // + defence + the audit re-check, P4F-14), each with a new nTweak;
    // only the defence re-requests batches beyond the pass-1/pass-2
    // ranges, and its range is the last 2000 blocks (the whole chain
    // here), while pass 2 starts at the mint height (3).
    {
        // One guard per block: two `log.lock()`s in a single expression
        // would self-deadlock (temporaries live to end of statement;
        // std::sync::Mutex is not reentrant).
        let g = alog.lock().unwrap();
        assert_eq!(g.filters.len(), 4, "a: pass 1 + pass 2 + defence + audit");
        for w in g.filters.windows(2) {
            assert_ne!(w[0], w[1], "a: every load uses a fresh tweak");
        }
        assert_eq!(
            g.requested[0],
            (0..8).collect::<Vec<_>>(),
            "a: pass 1 covers the whole range"
        );
        assert_eq!(
            g.requested[1],
            (3..8).collect::<Vec<_>>(),
            "a: pass 2 rescans from the mint height"
        );
        assert_eq!(
            g.requested.len(),
            4,
            "a: pass 1 + pass 2 + defence + audit batches"
        );
        assert_eq!(
            g.requested[2],
            (0..8).collect::<Vec<_>>(),
            "a: the defence re-scans the last 2000 blocks (whole chain)"
        );
        assert_eq!(
            g.requested[3],
            (0..8).collect::<Vec<_>>(),
            "a: the audit re-checks the main pass's one batch"
        );
    }
    {
        let g = blog.lock().unwrap();
        assert_eq!(g.filters.len(), 4, "b: pass 1 + pass 2 + defence + audit");
        for w in g.filters.windows(2) {
            assert_ne!(w[0], w[1], "b: every load uses a fresh tweak");
        }
        assert_eq!(
            g.requested[0],
            (0..8).collect::<Vec<_>>(),
            "b: pass 1 covers the whole range"
        );
        assert_eq!(
            g.requested[1],
            (3..8).collect::<Vec<_>>(),
            "b: pass 2 rescans from the mint height"
        );
        assert_eq!(
            g.requested.len(),
            4,
            "b: pass 1 + pass 2 + defence + audit batches"
        );
        assert_eq!(
            g.requested[2],
            (0..8).collect::<Vec<_>>(),
            "b: the defence re-scans the last 2000 blocks (whole chain)"
        );
        assert_eq!(
            g.requested[3],
            (0..8).collect::<Vec<_>>(),
            "b: the audit re-checks the main pass's one batch"
        );
    }
    // Pass 1's filteradd stays: the minted outpoint (36-byte wire form)
    // was pushed even though pass 1 could not use it. P4-A2-3 (Fable F25):
    // it goes to the ONE peer whose current-load share holds it — not to
    // every live peer.
    let mut e = Encoder::new();
    OutPoint {
        txid: funding.txid(),
        vout: 0,
    }
    .encode(&mut e)
    .unwrap();
    let wire = e.finish();
    assert_eq!(wire.len(), 36);
    let a_got = alog.lock().unwrap().added.contains(&wire);
    let b_got = blog.lock().unwrap().added.contains(&wire);
    assert_eq!(
        a_got as u32 + b_got as u32,
        1,
        "the minted outpoint must reach exactly one peer, not both"
    );
    let share = rl_spv::bloom::policy::share_of(&PART_KEY, &wire, 2);
    if share == 0 {
        assert!(a_got, "a: filteradd carried the minted outpoint");
    } else {
        assert!(b_got, "b: filteradd carried the minted outpoint");
    }
}

/// No minted outpoints → no second pass (P3-A4-4C): the wallet watched a
/// lone outpoint nothing in the range spent, so pass 1 mints nothing and
/// the scan ends after a single load per peer.
#[test]
fn no_minted_outpoints_no_second_pass() {
    let (a, alog) = FilterPeer::new(build_chain(8));
    let (b, blog) = FilterPeer::new(build_chain(8));
    let watch = WatchSet {
        hash160s: Vec::new(),
        outpoints: vec![OutPoint {
            txid: Hash256::from_stored([7u8; 32]),
            vout: 0,
        }],
        keyed: Default::default(),
        pubkeys: Vec::new(),
    };

    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&build_chain(8)),
        vec![Box::new(a), Box::new(b)],
        watch,
        PART_KEY,
        StdRng::seed_from_u64(9),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
    )
    .unwrap();
    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();

    // Pass 1 ends with one load per peer; the missing-tx defence then
    // re-requests the last 2000 blocks (the whole chain here) from
    // EVERY live peer under a fresh partition (P3-A4-12), and the audit
    // re-check re-requests a random 10 % of the main pass's batches
    // (the single batch here, P4F-14) — three loads and three batch
    // requests each.
    for (name, log) in [("a", &alog), ("b", &blog)] {
        let g = log.lock().unwrap();
        assert_eq!(g.filters.len(), 3, "{name}: pass 1 + defence + audit");
        assert_ne!(
            g.filters[0], g.filters[1],
            "{name}: the defence uses a fresh tweak"
        );
        assert_ne!(
            g.filters[1], g.filters[2],
            "{name}: the audit uses a fresh salt"
        );
        assert_eq!(
            g.requested.len(),
            3,
            "{name}: pass 1 batch + defence batch + audit batch"
        );
        assert_eq!(g.requested[0], (0..8).collect::<Vec<_>>());
        assert_eq!(
            g.requested[1],
            (0..8).collect::<Vec<_>>(),
            "{name}: the defence re-scans the last 2000 blocks (whole chain)"
        );
        assert_eq!(
            g.requested[2],
            (0..8).collect::<Vec<_>>(),
            "{name}: the audit re-checks the main pass's one batch"
        );
    }
    assert!(
        sink.0.iter().all(|ev| !matches!(ev, ScanEvent::Tx { .. })),
        "nothing matched"
    );
    assert_eq!(
        sink.0
            .iter()
            .filter(|ev| matches!(ev, ScanEvent::Done))
            .count(),
        1
    );
}

// --------------------------------------------------------------------
// P4-A6-F2 — PLAN §5.3: a peer that hasn't advanced its range in
// STALL_SECS seconds loses it to the survivors
// --------------------------------------------------------------------

/// The injected-clock scanner of the stall tests (the clock is an
/// external counter the driver advances one second per step).
type TestScanner = rl_spv::scan::Scanner<rl_spv::scan::MemoryHeaders, StdRng>;

/// Drive one step per simulated second (the injected clock advances
/// +1 s before each step) until the scanner reports done, emitting the
/// terminal `Done` event the same way [`TestScanner::run`] does. Fails
/// when `max_steps` pass without done — a scan that would wait forever
/// must be ended by the PLAN §5.3 retirement, not by the test budget.
fn drive_until_done(
    scanner: &mut TestScanner,
    time: &AtomicU32,
    sink: &mut VecSink,
    max_steps: u32,
) -> Result<u32, rl_spv::scan::ScanError> {
    let mut steps = 0u32;
    loop {
        time.store(NOW + steps, Ordering::Relaxed);
        let done = scanner.step(sink)?;
        if done {
            sink.event(ScanEvent::Done);
            return Ok(steps);
        }
        steps += 1;
        if steps > max_steps {
            return Err(rl_spv::scan::ScanError::Stalled {
                unconfirmed: 0,
                reasons: format!("test: still not done after {max_steps} simulated seconds"),
            });
        }
    }
}

/// `n` non-advancing `inv` announcements: they keep the scripted peer
/// "alive" (a non-empty queue is not exhausted) while confirming no
/// height — the trickle of bytes PLAN §5.3 exists to retire.
fn spam(n: usize) -> Vec<ScanMessage> {
    (0..n)
        .map(|i| {
            ScanMessage::Inv(vec![Inv {
                inv_type: InvType::Tx,
                hash: Hash256::from_stored([i as u8; 32]),
            }])
        })
        .collect()
}

/// A peer that keeps the session alive (trickling invs) but never
/// advances its requested range loses the range after STALL_SECS: it is
/// disconnected (not banned), its share re-partitions across the two
/// survivors under one fresh load, and the scan finishes on them with
/// the same events it would have produced without the staller.
#[test]
fn stalled_peer_loses_range_after_ten_seconds() {
    let blocks = build_chain(7);

    let (a, alog) = MemPeer::new();
    let (b, blog) = FilterPeer::new(blocks.clone());
    let (c, clog) = FilterPeer::new(blocks.clone());
    let (mut a, b, c) = (a, b, c);

    // A never answers a getdata — 1000 invs keep it "alive" well past
    // the 10 s mark, so without the retirement the scan could not
    // finish inside the budget below. B and C answer every request —
    // the range, then the missing-tx defence (PLAN §5.8) — dynamically,
    // like nodes that reply only to what they are asked for.
    for m in spam(1000) {
        a.enqueue(m);
    }

    let time = Arc::new(AtomicU32::new(NOW));
    let t = time.clone();
    let mut scanner = TestScanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b), Box::new(c)],
        watch_set(),
        PART_KEY,
        StdRng::seed_from_u64(7),
        Box::new(move || t.load(Ordering::Relaxed)),
        0,
        ScanControl::default(),
    )
    .unwrap();

    let mut sink = VecSink::default();
    let finished_at =
        drive_until_done(&mut scanner, &time, &mut sink, 50).expect("the retirement ends the scan");
    assert!(
        finished_at <= 31,
        "A lost its range at the 10 s mark; the survivors then read it again with its share and drained the missing-tx defence and the audit re-check in ~21 more steps, got {finished_at}"
    );

    // The full range was covered, Done last.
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

    // A was disconnected, not banned; the survivors stay connected.
    assert!(alog.lock().unwrap().disconnected);
    assert!(!blog.lock().unwrap().disconnected);
    assert!(!clog.lock().unwrap().disconnected);
    assert!(scanner.banned_until(0).is_none());
    assert!(scanner.banned_until(1).is_none());
    assert!(scanner.banned_until(2).is_none());

    // The retire re-partitions A's share across the survivors: no fresh
    // load for A, one for each survivor (one reload event); the
    // missing-tx defence then loads both survivors a third time; the
    // audit re-check a fourth.
    assert_eq!(alog.lock().unwrap().filters.len(), 1);
    assert_eq!(blog.lock().unwrap().filters.len(), 4);
    assert_eq!(clog.lock().unwrap().filters.len(), 4);
    assert_eq!(scanner.filter_loads(), 4);

    // Same events as a scan the two survivors would have run alone
    // (compared as multisets, so order between them is not asserted).
    let (b2, _) = MemPeer::new();
    let (c2, _) = MemPeer::new();
    let (mut b2, mut c2) = (b2, c2);
    for h in 0..7u64 {
        b2.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
        c2.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
    }
    let mut control = TestScanner::new(
        mem_headers(&blocks),
        vec![Box::new(b2), Box::new(c2)],
        watch_set(),
        PART_KEY,
        StdRng::seed_from_u64(8),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
    )
    .unwrap();
    let mut control_sink = VecSink::default();
    control.run(&mut control_sink).unwrap();

    let multiset = |v: &Vec<ScanEvent>| {
        let mut m: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for e in v {
            *m.entry(format!("{e:?}")).or_insert(0) += 1;
        }
        m
    };
    assert_eq!(
        multiset(&sink.0),
        multiset(&control_sink.0),
        "the scan on the survivors produces the same events"
    );
    assert!(matches!(control_sink.0.last(), Some(ScanEvent::Done)));
}

/// At exactly MIN_SCAN_PEERS a staller cannot lose its range — retiring
/// it would leave a single observer holding the wallet's whole element
/// set. The scanner keeps it and waits (no error path): the peer's late
/// answers finish the scan, and nothing was re-partitioned.
#[test]
fn stalled_peer_kept_at_min_peers() {
    let blocks = build_chain(7);

    let (a, alog) = MemPeer::new();
    let (b0, blog) = MemPeer::new();
    let (mut a, mut b) = (a, LivePeer(b0));

    // A trickles invs past the 10 s mark (12 steps), then finally
    // answers the whole range.
    for m in spam(12) {
        a.enqueue(m);
    }
    for h in 0..7u64 {
        a.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
    }
    // B answers the whole range early.
    for h in 0..7u64 {
        b.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
    }

    let time = Arc::new(AtomicU32::new(NOW));
    let t = time.clone();
    let mut scanner = TestScanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b)],
        watch_set(),
        PART_KEY,
        StdRng::seed_from_u64(9),
        Box::new(move || t.load(Ordering::Relaxed)),
        0,
        ScanControl::default(),
    )
    .unwrap();

    let mut sink = VecSink::default();
    let finished_at = drive_until_done(&mut scanner, &time, &mut sink, 50)
        .expect("A's late answers finish the scan");
    assert!(
        finished_at > 10,
        "the scan waited for the kept peer past the 10 s mark, finished at {finished_at}"
    );

    // The full range was covered, Done last.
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

    // Kept, not retired: never disconnected and nothing re-partitioned
    // (no reload for anyone beyond the initial load).
    assert!(!alog.lock().unwrap().disconnected);
    assert!(!blog.lock().unwrap().disconnected);
    assert_eq!(alog.lock().unwrap().filters.len(), 1);
    assert_eq!(blog.lock().unwrap().filters.len(), 1);
    assert_eq!(scanner.filter_loads(), 1);
    assert!(scanner.banned_until(0).is_none());
    assert!(scanner.banned_until(1).is_none());
}

/// A peer that advances its range every 9 s (under the STALL_SECS
/// threshold) never loses it: no retirement, no re-partition — the scan
/// finishes with its range intact. The gaps are bridged by inv trickles
/// so the session stays "alive" the whole time.
#[test]
fn peer_advancing_every_nine_seconds_keeps_its_range() {
    let blocks = build_chain(900);

    let (a, alog) = MemPeer::new();
    let (b, blog) = FilterPeer::new(blocks.clone());
    let (c, clog) = FilterPeer::new(blocks.clone());
    let (mut a, b, c) = (a, b, c);

    // A confirms batch 0 (500 heights), trickles 8 s of invs (gap <
    // STALL_SECS), then confirms batch 1. B and C answer every request
    // dynamically — the range, then the missing-tx defence (PLAN §5.8,
    // whose 2000-block window covers this 900-block chain) — like nodes
    // that reply only to what they are asked for.
    for h in 0..500u64 {
        a.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
    }
    for m in spam(8) {
        a.enqueue(m);
    }
    for h in 500..900u64 {
        a.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
    }

    let time = Arc::new(AtomicU32::new(NOW));
    let t = time.clone();
    let mut scanner = TestScanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b), Box::new(c)],
        watch_set(),
        PART_KEY,
        StdRng::seed_from_u64(10),
        Box::new(move || t.load(Ordering::Relaxed)),
        0,
        ScanControl::default(),
    )
    .unwrap();

    let mut sink = VecSink::default();
    let finished_at = drive_until_done(&mut scanner, &time, &mut sink, 2500)
        .expect("a peer advancing every 9 s never stalls");
    assert!(
        finished_at <= 2307,
        "the main pass plus defence and audit re-check must drain inside the budget, got {finished_at}"
    );

    // The full range was covered, Done last.
    let progress: BTreeSet<u64> = sink
        .0
        .iter()
        .filter_map(|e| match e {
            ScanEvent::Progress { height } => Some(*height),
            _ => None,
        })
        .collect();
    assert_eq!(progress, (0..900).collect::<BTreeSet<_>>());
    assert!(matches!(sink.0.last(), Some(ScanEvent::Done)));

    // A kept its range: never disconnected, no ban, and no retirement
    // reload — A sees exactly the initial load plus the 500-block
    // cadence. Its queue drains in the main pass, so by the time the
    // later passes start it is no longer a live peer: the defence loads
    // (and its own cadence, and the audit re-check's, which re-requests
    // a 500-tall batch under the re-salt) reached only B and C.
    let af = alog.lock().unwrap().filters.len();
    let bf = blog.lock().unwrap().filters.len();
    let cf = clog.lock().unwrap().filters.len();
    assert!(!alog.lock().unwrap().disconnected);
    assert_eq!(af, 2, "A: initial load + the 500-block cadence");
    assert_eq!(
        bf, 6,
        "B: those two + the defence load + the defence's own cadence + the audit load + the audit's own cadence"
    );
    assert_eq!(
        cf, 6,
        "C: those two + the defence load + the defence's own cadence + the audit load + the audit's own cadence"
    );
    assert_eq!(scanner.filter_loads(), 6);
    assert!(scanner.banned_until(0).is_none());
    assert!(scanner.banned_until(1).is_none());
    assert!(scanner.banned_until(2).is_none());
}

// --------------------------------------------------------------------
// P6-A2o — a peer that lags the group is retired (the dribble hole)
// --------------------------------------------------------------------

/// The heights the sink saw confirmed (Progress is emitted once per
/// height; the set ignores any re-emission across passes).
fn progress_of(sink: &VecSink) -> BTreeSet<u64> {
    sink.0
        .iter()
        .filter_map(|e| match e {
            ScanEvent::Progress { height } => Some(*height),
            _ => None,
        })
        .collect()
}

/// (a) A peer that confirms one height every ~8 s never reaches the
/// 10 s total-silence stall (every confirmation resets the clock) —
/// but the rest of the group confirms each batch while it dribbles,
/// so it lags the group past `LAG_SECS` and is retired; the scan then
/// finishes on the survivors instead of holding every batch open
/// until the caller's wall-clock guard kills it (P6-A2l: 4 of 5
/// fresh-wallet syncs froze at the last batch boundary this way).
///
/// On `main` (no lag rule) the dribbler needs ~4792 s to confirm the
/// full range, so the scan cannot finish inside the budget and this
/// test fails; with the lag rule it is retired at t≈500, the survivors read
/// what it left open again, and the whole scan (main + defence + audit)
/// lands well under 2600 s.
#[test]
fn dribbling_peer_retired_when_the_group_is_ahead() {
    let blocks = build_chain(600);

    // The dribbler: one merkleblock per 8 messages, inv spam in
    // between. The queue never drains within the scan, so the session
    // stays alive; its advances come every ~8 s — under STALL_SECS.
    let (a, alog) = MemPeer::new();
    let mut a = a;
    for h in 0..600u64 {
        a.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
        for m in spam(7) {
            a.enqueue(m);
        }
    }
    // Two honest peers that answer every request (main, defence and
    // audit passes alike) and stay alive between them.
    let (b, blog) = FilterPeer::new(blocks.clone());
    let (c, clog) = FilterPeer::new(blocks.clone());

    let time = Arc::new(AtomicU32::new(NOW));
    let t = time.clone();
    let mut scanner = TestScanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b), Box::new(c)],
        watch_set(),
        PART_KEY,
        StdRng::seed_from_u64(7),
        Box::new(move || t.load(Ordering::Relaxed)),
        0,
        ScanControl::default(),
    )
    .unwrap();

    let mut sink = VecSink::default();
    let finished_at = drive_until_done(&mut scanner, &time, &mut sink, 4000)
        .expect("the retirement ends the scan");
    assert!(
        finished_at < 2600,
        "the dribbler must be retired (at t≈500), not held open — got {finished_at}"
    );

    // The full range was covered, Done last.
    assert_eq!(progress_of(&sink), (0..600).collect::<BTreeSet<_>>());
    assert!(matches!(sink.0.last(), Some(ScanEvent::Done)));

    // The dribbler was retired: disconnected, not banned (slowness is
    // not misbehaviour); the survivors stay connected.
    assert!(
        alog.lock().unwrap().disconnected,
        "a lagging peer is retired exactly like a stalled one"
    );
    assert!(!blog.lock().unwrap().disconnected);
    assert!(!clog.lock().unwrap().disconnected);
    assert!(scanner.banned_until(0).is_none());
    assert!(scanner.banned_until(1).is_none());
    assert!(scanner.banned_until(2).is_none());

    // The retirement re-partitions the dribbler's share across the
    // survivors (one fresh load each, none for the retired peer); the
    // 500-block cadence then reloads them mid-main, and the missing-tx
    // defence and the audit re-check each load again — with their own
    // cadence reloads: seven loads total, while the retired peer sees
    // exactly the initial one.
    assert_eq!(
        alog.lock().unwrap().filters.len(),
        1,
        "a retired peer is not reloaded"
    );
    assert_eq!(blog.lock().unwrap().filters.len(), 7);
    assert_eq!(clog.lock().unwrap().filters.len(), 7);
    assert_eq!(scanner.filter_loads(), 7);
}

/// (b) An evenly slow group of honest peers — everyone confirms on
/// the same slow cadence, nobody runs ahead — retires nobody. Each
/// peer's open heights are unconfirmed by the rest of the group too
/// (share 0 percent), so the lag mark never sets even though the scan
/// runs for thousands of seconds; the stall clock stays clear as well
/// (advances every 8 s < STALL_SECS).
#[test]
fn evenly_slow_group_retires_nobody() {
    let blocks = build_chain(300);

    // Three peers on the identical slow cadence: one confirmation
    // every 8 messages. Each confirms height k at t = 8k, so at any
    // moment all three owe exactly the same heights — nobody is ahead
    // of anyone.
    let mk = || {
        let (p, log) = MemPeer::new();
        let mut p = p;
        for h in 0..300u64 {
            p.enqueue(ScanMessage::MerkleBlock(merkleblock(
                &blocks[h as usize],
                &[],
            )));
            for m in spam(7) {
                p.enqueue(m);
            }
        }
        (p, log)
    };
    let (p0, l0) = mk();
    let (p1, l1) = mk();
    let (p2, l2) = mk();

    let time = Arc::new(AtomicU32::new(NOW));
    let t = time.clone();
    let mut scanner = TestScanner::new(
        mem_headers(&blocks),
        vec![Box::new(p0), Box::new(p1), Box::new(p2)],
        watch_set(),
        PART_KEY,
        StdRng::seed_from_u64(9),
        Box::new(move || t.load(Ordering::Relaxed)),
        0,
        ScanControl::default(),
    )
    .unwrap();

    let mut sink = VecSink::default();
    // The last confirmation lands at t = 8*299 = 2392 — the scan runs
    // far beyond LAG_SECS, so the lag check ran for its whole life.
    let finished_at = drive_until_done(&mut scanner, &time, &mut sink, 3000)
        .expect("an evenly slow group still finishes");
    assert!(
        finished_at > 2300,
        "the cadence actually drove the clock (t={finished_at})"
    );

    assert_eq!(progress_of(&sink), (0..300).collect::<BTreeSet<_>>());
    assert!(matches!(sink.0.last(), Some(ScanEvent::Done)));

    // Nobody retired, nobody banned, no re-partition: the initial load
    // plus the missing-tx defence load are all the filter traffic
    // (300 blocks stay under the 500-block cadence, so no mid-pass
    // reloads). The lag check ran for the scan's whole life and never
    // fired — an evenly slow group is not a lagging peer.
    assert!(!l0.lock().unwrap().disconnected);
    assert!(!l1.lock().unwrap().disconnected);
    assert!(!l2.lock().unwrap().disconnected);
    assert!(scanner.banned_until(0).is_none());
    assert!(scanner.banned_until(1).is_none());
    assert!(scanner.banned_until(2).is_none());
    assert_eq!(
        scanner.filter_loads(),
        2,
        "no retirement, so no re-partition reload"
    );
}

/// (c) With only `MIN_SCAN_PEERS` live peers, the scan never retires a
/// peer for lag: the fast peer finishes the range long before the
/// dribbler, whose lag mark is older than LAG_SECS for the whole tail of
/// the scan, but retiring him would leave fewer than MIN_SCAN_PEERS
/// live, so the main pass keeps him — the same too-few rule as the
/// stall retirement — and waits for him. He is never banned (slowness
/// is not misbehaviour), and the main pass is never re-partitioned
/// without him (no phase-0 reload after the initial one). The
/// best-effort defence pass may still drop him from the pass exactly
/// like a staller (existing `retire_stalled` semantics: the scan is
/// already complete there); the scan finishes either way.
#[test]
fn min_scan_peers_live_protects_a_lagging_peer() {
    let blocks = build_chain(300);

    // The dribbler: one confirmation every 8 messages, his main pass
    // landing its last confirmation at t=8*299=2392. The inv pad keeps
    // his session alive past the scan's end (~t=4793) — he stays the
    // live, lagging peer the floor protects, not a dead one.
    let (a, alog) = MemPeer::new();
    let mut a = a;
    for h in 0..300u64 {
        a.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
        for m in spam(7) {
            a.enqueue(m);
        }
    }
    for _ in 0..2400 {
        a.enqueue(spam(1)[0].clone());
    }
    // The fast peer: the main pass immediately (t=0..299), then inv
    // spam pads to the defence re-check (first at t=2393 — the t=2392
    // slot is the pass boundary itself, consumed before the defence
    // exists). His queue then drains; when both peers are quiet the
    // best-effort defence is abandoned and the scan finishes.
    let (b, blog) = MemPeer::new();
    let mut b = b;
    let mb = |h: u64| ScanMessage::MerkleBlock(merkleblock(&blocks[h as usize], &[]));
    let pad = spam(1)[0].clone();
    for h in 0..300u64 {
        b.enqueue(mb(h));
    }
    for _ in 0..2093 {
        b.enqueue(pad.clone());
    }
    for h in 0..300u64 {
        b.enqueue(mb(h));
    }
    for _ in 0..2100 {
        b.enqueue(pad.clone());
    }

    let time = Arc::new(AtomicU32::new(NOW));
    let t = time.clone();
    let mut scanner = TestScanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b)],
        watch_set(),
        PART_KEY,
        StdRng::seed_from_u64(11),
        Box::new(move || t.load(Ordering::Relaxed)),
        0,
        ScanControl::default(),
    )
    .unwrap();

    let mut sink = VecSink::default();
    let finished_at = drive_until_done(&mut scanner, &time, &mut sink, 8000)
        .expect("the protected peer still finishes");
    assert!(
        finished_at > 2300,
        "the scan waited for the protected peer through the main pass (t={finished_at})"
    );

    assert_eq!(progress_of(&sink), (0..300).collect::<BTreeSet<_>>());
    assert!(matches!(sink.0.last(), Some(ScanEvent::Done)));
    assert!(
        !blog.lock().unwrap().disconnected,
        "the fast peer is never retired"
    );
    assert!(scanner.banned_until(0).is_none());
    assert!(scanner.banned_until(1).is_none());
    // The main pass was never re-partitioned without the protected
    // peer: the only filter traffic is the initial load and the
    // defence's own load, which the protected peer still receives —
    // his lag mark aged past LAG_SECS for the whole tail of the scan
    // and the too-few rule refused to act.
    assert_eq!(alog.lock().unwrap().filters.len(), 2);
    assert_eq!(blog.lock().unwrap().filters.len(), 2);
    assert_eq!(scanner.filter_loads(), 2);
}

// --------------------------------------------------------------------
// P5-A0-3: the stop flag cancels a scan at its batch boundaries
// --------------------------------------------------------------------

/// One `step`, advancing the test clock 1 s (a peer advancing every
/// step never trips the 10 s stall retirement).
fn tick(
    scanner: &mut TestScanner,
    time: &AtomicU32,
    sink: &mut VecSink,
) -> Result<bool, rl_spv::scan::ScanError> {
    time.store(time.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
    scanner.step(sink)
}

/// The stop flag (P5-A0-3) cancelled mid-pass stops the scan WITHIN ONE
/// BATCH of the request: batch 0 completes and is popped before the
/// flag trips; the in-flight batch 1 is the last one to finish, and its
/// completion boundary is where the scanner returns the typed
/// `ScanError::Cancelled`. Nothing is half-written — the mark holds
/// exactly the finished batches (0..1000, a batch boundary) — and the
/// cancelled scanner RESUMES: cleared flag, batch 2 completes, no
/// duplicate `Progress` events for the kept heights.
#[test]
fn stop_flag_cancels_at_the_next_batch_boundary() {
    // 3500 blocks = 7 batches; only 4 fit in flight per peer, so the
    // scan must be cancelled long before it finishes.
    let blocks = build_chain(3500);
    let (a, _alog) = FilterPeer::new(blocks.clone());
    let (mut b, _blog) = MemPeer::new();
    // B confirms by hand: heights 0..1500 (batches 0..2), one block per
    // step. A answers every request dynamically. The trailing inv is a
    // spacer: it keeps B's scripted queue non-empty past the last block,
    // so B is not retired (drained) in the very step the mark reaches
    // 1500 — the scanner ignores invs (the mempool watcher's surface).
    for h in 0..1500u64 {
        b.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
    }
    for m in spam(1) {
        b.enqueue(m);
    }
    let time = Arc::new(AtomicU32::new(NOW));
    let t = time.clone();
    let stop = Arc::new(AtomicBool::new(false));
    // P6-F017b: this test's OWN control — the scanner reads only these
    // tokens, so this test's stop leaks into no other scan running in
    // the binary (and no other test's stop reaches this scan).
    let control = ScanControl {
        stop: Arc::clone(&stop),
        pause: Arc::new(AtomicBool::new(false)),
    };

    let mut scanner = TestScanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b)],
        watch_set(),
        PART_KEY,
        StdRng::seed_from_u64(11),
        Box::new(move || t.load(Ordering::Relaxed)),
        0,
        control,
    )
    .unwrap();
    let mut sink = VecSink::default();

    // Batch 0 completes (~500 steps: both peers deliver one block each
    // per step). The flag is still clear — the scan proceeds.
    for step in 0..1200 {
        tick(&mut scanner, &time, &mut sink).unwrap_or_else(|e| panic!("step {step}: {e:?}"));
        if scanner.progress().len() >= 500 {
            break;
        }
    }
    assert_eq!(scanner.progress().len(), 500, "batch 0 is finished");
    let mark_at_stop = 500u64;

    // The user cancels now. The next COMPLETED batch (1) is the last
    // work done — at most one in-flight batch finishes after the
    // request — and the boundary returns the typed cancel.
    stop.store(true, Ordering::SeqCst);
    let mut cancelled = None;
    for _ in 0..1200 {
        match tick(&mut scanner, &time, &mut sink) {
            Ok(_) => {}
            Err(e) => {
                cancelled = Some(e);
                break;
            }
        }
    }
    let err = cancelled.expect("the cancelled scan ends, it does not finish");
    assert!(
        matches!(err, rl_spv::scan::ScanError::Cancelled),
        "the cancel is typed Cancelled (a resume point), not Stalled — the caller would retry: {err:?}"
    );
    assert!(!scanner.is_done(), "a cancelled scan is not done");
    assert_eq!(
        scanner.progress().len(),
        (mark_at_stop + BATCH_SIZE) as usize,
        "stopped within one batch: the mark advanced by exactly the one in-flight batch"
    );
    assert_eq!(
        *scanner.progress().iter().max().unwrap(),
        mark_at_stop + BATCH_SIZE - 1,
        "the mark sits on a finished-batch boundary"
    );

    // Resume: the flag clears, and the scanner continues from its mark
    // — batch 2 completes, and the kept heights are NOT re-reported.
    stop.store(false, Ordering::SeqCst);
    for step in 0..1200 {
        tick(&mut scanner, &time, &mut sink)
            .unwrap_or_else(|e| panic!("resume step {step}: {e:?}"));
        if scanner.progress().len() >= 1500 {
            break;
        }
    }
    assert_eq!(
        scanner.progress().len(),
        1500,
        "the resume continues from the mark"
    );
    let reported: BTreeSet<u64> = sink
        .0
        .iter()
        .filter_map(|e| match e {
            ScanEvent::Progress { height } => Some(*height),
            _ => None,
        })
        .collect();
    assert_eq!(
        reported,
        scanner.progress().clone(),
        "no duplicate Progress events: the kept batches are not re-reported on resume"
    );
}

/// A stop requested BEFORE the scan starts is honoured at the first
/// batch boundary — the initial `filterload` batch request — with the
/// typed cancel and no work done: the mark is empty, and construction
/// never touches a peer's range.
#[test]
fn stop_flag_set_before_construction_cancels_the_initial_load() {
    let blocks = build_chain(1000);
    let (a, alog) = FilterPeer::new(blocks.clone());
    let (b, _) = FilterPeer::new(blocks.clone());
    let time = Arc::new(AtomicU32::new(NOW));
    let t = time.clone();
    let stop = Arc::new(AtomicBool::new(true)); // already set
    // P6-F017b: the pre-set stop lives in this test's OWN control — no
    // process-wide static, so a parallel scan never sees it.
    let control = ScanControl {
        stop: Arc::clone(&stop),
        pause: Arc::new(AtomicBool::new(false)),
    };

    let res = TestScanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b)],
        watch_set(),
        PART_KEY,
        StdRng::seed_from_u64(12),
        Box::new(move || t.load(Ordering::Relaxed)),
        0,
        control,
    );
    let err = match res {
        Err(e) => e,
        Ok(_) => panic!("a pre-set flag must cancel the initial load"),
    };
    assert!(
        matches!(err, rl_spv::scan::ScanError::Cancelled),
        "the cancel is typed Cancelled, not a construction failure: {err:?}"
    );
    // No batch reached any peer: the requested log is empty.
    assert!(
        alog.lock().unwrap().requested.is_empty(),
        "no batch was requested before the cancel"
    );
}

/// P6-A2o-F1: the lag check walks the open heights at most once per clock
/// second. `mask` keeps every height of the pass, so a walk on every step
/// made a full-history mainnet scan quadratic (210 -> 30 blocks/s by height
/// 179,500). With a frozen clock many steps cost one walk; the next second
/// costs one more. (On `main` there is no gate: one walk per step.)
#[test]
fn lag_walk_runs_at_most_once_per_clock_second() {
    let blocks = build_chain(600);
    let (b, _blog) = FilterPeer::new(blocks.clone());
    let (c, _clog) = FilterPeer::new(blocks.clone());
    let time = Arc::new(AtomicU32::new(NOW));
    let t = time.clone();
    let mut scanner = TestScanner::new(
        mem_headers(&blocks),
        vec![Box::new(b), Box::new(c)],
        watch_set(),
        PART_KEY,
        StdRng::seed_from_u64(11),
        Box::new(move || t.load(Ordering::Relaxed)),
        0,
        ScanControl::default(),
    )
    .unwrap();
    let mut sink = VecSink::default();
    for _ in 0..40 {
        assert!(
            !scanner.step(&mut sink).unwrap(),
            "600 blocks outlast 40 steps"
        );
    }
    assert_eq!(
        scanner.lag_walks(),
        1,
        "40 steps in one clock second: one lag walk"
    );
    time.fetch_add(1, Ordering::Relaxed);
    for _ in 0..40 {
        assert!(
            !scanner.step(&mut sink).unwrap(),
            "600 blocks outlast 80 steps"
        );
    }
    assert_eq!(
        scanner.lag_walks(),
        2,
        "the next clock second: one more walk"
    );
}

/// P6-X33: a lag walk visits the OPEN heights only (the batches in
/// flight), however far the scan has run. Before, it walked `mask`, which
/// keeps every height of the pass, with a `pass_done` probe per entry: on a
/// full-history mainnet scan one walk reached about a second by height
/// ~1.41 M, so the once-per-second gate let a walk through on every step
/// and the scan crawled at about 1 block/s (P5-G: 24.8 min for the whole
/// history; the P6-G preflight was stopped after 38 min at h1,412,366).
/// Here the clock ticks every 500 steps of a 40,000-block scan, so walks
/// run from start to end; the largest must stay within the in-flight
/// window, not grow with the heights already scanned.
#[test]
fn lag_walk_covers_the_open_heights_not_the_whole_pass() {
    const N: u64 = 40_000;
    let blocks = build_chain(N);
    let (b, _blog) = FilterPeer::new(blocks.clone());
    let (c, _clog) = FilterPeer::new(blocks.clone());
    let time = Arc::new(AtomicU32::new(NOW));
    let t = time.clone();
    let mut scanner = TestScanner::new(
        mem_headers(&blocks),
        vec![Box::new(b), Box::new(c)],
        watch_set(),
        PART_KEY,
        StdRng::seed_from_u64(33),
        Box::new(move || t.load(Ordering::Relaxed)),
        0,
        ScanControl::default(),
    )
    .unwrap();
    let mut sink = VecSink::default();
    let mut steps = 0u64;
    while !scanner.step(&mut sink).unwrap() {
        steps += 1;
        if steps.is_multiple_of(500) {
            time.fetch_add(1, Ordering::Relaxed);
        }
        assert!(steps < 10_000_000, "the scan must finish");
    }
    assert!(
        scanner.lag_walks() >= 20,
        "walks ran through the whole scan: {} in {steps} steps",
        scanner.lag_walks()
    );
    // Two peers, each with at most MAX_INFLIGHT_BATCHES batches of
    // BATCH_SIZE heights in flight.
    let window = 2 * rl_spv::scan::scanner::MAX_INFLIGHT_BATCHES as u64 * BATCH_SIZE;
    assert!(
        scanner.lag_walk_max() <= window,
        "a lag walk visited {} heights; the in-flight window is {window} (pass: {N})",
        scanner.lag_walk_max()
    );
}

// --------------------------------------------------------------------
// P6-X107 — the stall clock starts when a peer begins to owe, and two
// equally slow peers do not hide each other from the lag rule
// --------------------------------------------------------------------

/// A [`FilterPeer`] that delivers at most one merkleblock per `gap_ms` of
/// the test's clock, and at most `answers` in all (then its [`End`] comes).
struct RatePeer {
    inner: FilterPeer,
    clock_ms: Arc<std::sync::atomic::AtomicU64>,
    rate: Rate,
    due_ms: u64,
    disconnected: bool,
    /// When this peer delivers next (`u64::MAX`: it has nothing to
    /// deliver), for [`RateScan::step`].
    next_ms: Arc<std::sync::atomic::AtomicU64>,
}

impl RatePeer {
    /// Whether the next queued message is one this peer still delivers.
    fn deliverable(&self) -> Option<bool> {
        let block = matches!(self.inner.queue.front()?, ScanMessage::MerkleBlock(_));
        let open = !self.disconnected || self.rate.end == End::TalksOn;
        let more = self.rate.answers > 0 || self.rate.end == End::Forges;
        (open && (!block || more)).then_some(block)
    }

    fn publish_next(&self) {
        let next = self.deliverable().map_or(u64::MAX, |_| self.due_ms);
        self.next_ms.store(next, Ordering::Relaxed);
    }
}

impl ScanPeer for RatePeer {
    fn load_filter(&mut self, filter: &BloomFilter) -> Result<(), rl_spv::scan::PeerError> {
        self.inner.load_filter(filter)
    }
    fn request_filtered_blocks(&mut self, heights: &[u64]) -> Result<(), rl_spv::scan::PeerError> {
        // A 30 ms round trip.
        let now = self.clock_ms.load(Ordering::Relaxed);
        self.due_ms = self.due_ms.max(now + 30);
        self.inner.request_filtered_blocks(heights)?;
        self.publish_next();
        Ok(())
    }
    fn request_txs(&mut self, txids: &[Hash256]) -> Result<(), rl_spv::scan::PeerError> {
        self.inner.request_txs(txids)
    }
    fn add_elements(&mut self, items: &[Vec<u8>]) -> Result<(), rl_spv::scan::PeerError> {
        self.inner.add_elements(items)
    }
    fn next_message(&mut self) -> Option<ScanMessage> {
        let now = self.clock_ms.load(Ordering::Relaxed);
        let block = self.deliverable()?;
        if now < self.due_ms {
            return None;
        }
        let mut msg = self.inner.next_message();
        if block && self.rate.answers == 0 {
            self.rate.end = End::Silent;
            if let Some(ScanMessage::MerkleBlock(mb)) = msg {
                msg = Some(ScanMessage::MerkleBlock(corrupt(mb)));
            }
        } else if block {
            self.rate.answers -= 1;
            if now < self.rate.fast_after_ms {
                self.due_ms = now + self.rate.gap_ms;
            }
        }
        self.publish_next();
        msg
    }
    fn exhausted(&self) -> bool {
        let ended = self.rate.answers == 0 && self.rate.end == End::Dies;
        self.disconnected || ended && !matches!(self.deliverable(), Some(false))
    }
    fn disconnect(&mut self) {
        self.disconnected = true;
        self.inner.log.lock().unwrap().disconnected = true;
        self.publish_next();
    }
}

/// What a [`RatePeer`] does when its `answers` are used up.
#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    /// It says no more; the session stays open.
    Silent,
    /// The session closes.
    Dies,
    /// It sends one forged block.
    Forges,
    /// It never ends, and messages of it still come after it was retired
    /// (they were read off the socket before).
    TalksOn,
}

/// How fast a [`RatePeer`] answers, and how many merkleblocks in all.
#[derive(Clone, Copy, Debug)]
struct Rate {
    gap_ms: u64,
    /// From this time on there is no gap any more.
    fast_after_ms: u64,
    answers: usize,
    end: End,
}

/// 100 blocks/s: one message per step of [`RateScan::step`].
const FAST: Rate = Rate {
    gap_ms: 0,
    fast_after_ms: u64::MAX,
    answers: usize::MAX,
    end: End::Silent,
};

const fn slow(gap_ms: u64) -> Rate {
    Rate { gap_ms, ..FAST }
}

/// A fast peer that ends after `answers` merkleblocks.
const fn ends(answers: usize, end: End) -> Rate {
    Rate {
        answers,
        end,
        ..FAST
    }
}

/// A scanner over [`RatePeer`]s on a 10 ms clock.
struct RateScan {
    scanner: TestScanner,
    clock_ms: Arc<std::sync::atomic::AtomicU64>,
    logs: Vec<Arc<Mutex<PeerLog>>>,
    next_ms: Vec<Arc<std::sync::atomic::AtomicU64>>,
    sink: VecSink,
}

impl RateScan {
    fn new(nblocks: u64, rates: &[Rate]) -> Self {
        Self::over(build_chain(nblocks), watch_set(), rates)
    }

    fn over(blocks: Vec<Block>, watch: WatchSet, rates: &[Rate]) -> Self {
        let clock_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let mut logs = Vec::new();
        let mut nexts = Vec::new();
        let peers: Vec<Box<dyn ScanPeer>> = rates
            .iter()
            .map(|r| {
                let (inner, log) = FilterPeer::new(blocks.clone());
                logs.push(log);
                let next_ms = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX));
                nexts.push(Arc::clone(&next_ms));
                Box::new(RatePeer {
                    inner,
                    clock_ms: Arc::clone(&clock_ms),
                    rate: *r,
                    due_ms: 0,
                    disconnected: false,
                    next_ms,
                }) as Box<dyn ScanPeer>
            })
            .collect();
        let t = Arc::clone(&clock_ms);
        let scanner = TestScanner::new(
            mem_headers(&blocks),
            peers,
            watch,
            PART_KEY,
            StdRng::seed_from_u64(107),
            Box::new(move || NOW + (t.load(Ordering::Relaxed) / 1000) as u32),
            0,
            ScanControl::default(),
        )
        .unwrap();
        Self {
            scanner,
            clock_ms,
            logs,
            next_ms: nexts,
            sink: VecSink::default(),
        }
    }

    /// One step, 10 ms after the last one, or at the next delivery when
    /// that is more than a round trip away (at most 500 ms): a step with
    /// nothing to do waits in real time.
    fn step(&mut self) -> bool {
        let now = self.clock_ms.load(Ordering::Relaxed);
        let next = self.next_ms.iter().map(|n| n.load(Ordering::Relaxed)).min();
        let at = match next {
            Some(next) if next > now + 30 => next.min(now + 500),
            _ => now + 10,
        };
        self.clock_ms.store(at, Ordering::Relaxed);
        self.scanner.step(&mut self.sink).expect("the scan goes on")
    }

    fn secs(&self) -> f64 {
        self.clock_ms.load(Ordering::Relaxed) as f64 / 1000.0
    }

    /// Which peers the scanner has disconnected.
    fn gone(&self) -> Vec<bool> {
        self.logs
            .iter()
            .map(|l| l.lock().unwrap().disconnected)
            .collect()
    }

    /// Step until `until` holds (or the scan is done); panics after
    /// `max_secs` of the test's clock. Returns the clock.
    fn run_until(&mut self, max_secs: f64, until: impl Fn(&Self) -> bool) -> f64 {
        loop {
            let done = self.step();
            if done || until(self) {
                return self.secs();
            }
            assert!(
                self.secs() < max_secs,
                "nothing happened in {max_secs} s: gone={:?}",
                self.gone()
            );
        }
    }
}

/// Mainnet, 11-29: two fast peers (1,551 and 548 blocks/s) and two slow
/// ones (17 each). The fast ones were retired as "stalled" when the first
/// batch was complete: they had waited for the slow ones all that time,
/// and were judged by a clock from before the request. The slow ones stayed
/// for good. Now the fast ones stay and the slow ones go.
#[test]
fn two_fast_two_slow_retires_the_slow_ones() {
    let mut rs = RateScan::new(4000, &[FAST, FAST, slow(70), slow(70)]);
    // Batch 0 is complete at 35 s (500 blocks at 70 ms); the fast peers
    // are through their window of 2,000 blocks at 20 s.
    let t = rs.run_until(60.0, |rs| rs.gone().contains(&true));
    assert_eq!(
        rs.gone(),
        [false, false, true, true],
        "the slow peers are retired (at {t} s), both fast ones stay"
    );
    assert!(
        t > 36.0,
        "the fast peers were asked for batch 4 first ({t} s)"
    );
    rs.run_until(200.0, |_| false);
    assert_eq!(
        rs.gone(),
        [false, false, true, true],
        "to the end of the scan"
    );
    assert_eq!(progress_of(&rs.sink), (0..4000).collect::<BTreeSet<_>>());
}

/// P6-X107-f1: a peer without a pace yet makes nobody far slower, and is
/// not far slower itself. One that serves a tenth of the others is.
#[test]
fn a_peer_without_a_pace_makes_nobody_far_slower() {
    let mut rs = RateScan::new(4000, &[FAST, slow(14), ends(0, End::Silent)]);
    rs.run_until(6.0, |rs| rs.secs() >= 5.0);
    let far = [0, 1, 2].map(|p| rs.scanner.far_slower(p));
    assert_eq!(far, [false; 3], "71 blocks/s of 100");
    let mut rs = RateScan::new(4000, &[FAST, FAST, slow(100), ends(0, End::Silent)]);
    rs.run_until(6.0, |rs| rs.secs() >= 5.0);
    let far = [0, 1, 2, 3].map(|p| rs.scanner.far_slower(p));
    assert_eq!(far, [false, false, true, false]);
}

/// One fast and one slow peer: the floor keeps both, over several batch
/// boundaries, and the fast one is never disconnected.
#[test]
fn one_fast_one_slow_keeps_both() {
    let mut rs = RateScan::new(3000, &[FAST, slow(50)]);
    while rs.secs() < 60.0 {
        assert!(!rs.step());
        assert_eq!(rs.gone(), [false, false], "at {} s", rs.secs());
    }
    let done = rs.scanner.progress().len();
    assert!(done >= 1000, "two batches went by: {done}");
}

/// A peer that owes and never answers is retired 10 s after its first
/// request, as before.
#[test]
fn silent_peer_that_owes_is_retired_at_ten_seconds() {
    let silent = ends(0, End::Silent);
    let mut rs = RateScan::new(3000, &[FAST, FAST, silent]);
    let t = rs.run_until(30.0, |rs| rs.gone().contains(&true));
    assert_eq!(rs.gone(), [false, false, true]);
    assert!((10.0..11.0).contains(&t), "retired at {t} s");
}

/// A peer that confirmed its whole window, waited 15 s for a slow one, was
/// asked for the next batch and then fell silent is retired 10 s after that
/// request, not at it.
#[test]
fn peer_silent_after_an_idle_wait_is_retired_ten_seconds_after_the_request() {
    let fades = ends(2000, End::Silent);
    let mut rs = RateScan::new(4000, &[fades, FAST, FAST, slow(70)]);
    let asked = rs.run_until(60.0, |rs| rs.logs[0].lock().unwrap().requested.len() == 5);
    assert!((34.0..36.0).contains(&asked), "batch 4 asked at {asked} s");
    assert_eq!(
        rs.gone(),
        [false; 4],
        "nobody is retired at the request itself"
    );
    let t = rs.run_until(60.0, |rs| rs.gone()[0]);
    assert!(
        (asked + 9.0..asked + 11.1).contains(&t),
        "asked at {asked} s, retired at {t} s"
    );
}

/// The defence and audit passes start from a fresh clock too: the fast
/// peer waited 18 s for the slow one at the end of each pass, and stays.
#[test]
fn fast_peer_stays_through_the_defence_and_audit() {
    let mut rs = RateScan::new(600, &[FAST, slow(40)]);
    let t = rs.run_until(200.0, |_| false);
    assert_eq!(rs.gone(), [false, false], "done at {t} s");
    // Main load, its 500-block cadence, the defence, its cadence, the
    // audit: every pass ran with both peers.
    assert!(rs.scanner.filter_loads() >= 5);
    assert!(t > 45.0, "all passes ran at the slow peer's pace: {t} s");
}

/// In the defence pass a peer that waited at the end of the main pass and
/// then falls silent loses its place 10 s after the defence request, not
/// at it.
#[test]
fn peer_silent_in_the_defence_is_retired_ten_seconds_after_the_request() {
    let fades = ends(600, End::Silent);
    let mut rs = RateScan::new(600, &[fades, FAST, slow(40)]);
    // The main pass asks for batches 0 and 1; the next request is the
    // defence's.
    let asked = rs.run_until(60.0, |rs| rs.logs[0].lock().unwrap().requested.len() >= 3);
    assert!(asked > 20.0, "the main pass ran at the slow pace: {asked}");
    assert_eq!(rs.gone(), [false; 3]);
    let t = rs.run_until(60.0, |rs| rs.gone()[0]);
    assert!(
        (asked + 9.0..asked + 11.1).contains(&t),
        "asked at {asked} s, retired at {t} s"
    );
}

/// A watch set of `n` addresses, and a chain of `nblocks` in which a block
/// pays each of them at every height of `at`.
fn paid_chain(nblocks: u64, n: u8, at: &[u64]) -> (WatchSet, Vec<Block>, Vec<Hash256>) {
    let hash160s: Vec<[u8; 20]> = (1..=n).map(|i| [i; 20]).collect();
    let mut extras: Vec<Vec<RawTx>> = vec![Vec::new(); nblocks as usize];
    let mut txids = Vec::new();
    for &h in at {
        for h160 in &hash160s {
            let mut tx = make_tx(5_000_000 + txids.len() as u32);
            tx.outputs = vec![TxOut {
                value: 1000,
                script: p2pkh_script(h160),
            }];
            txids.push(tx.txid());
            extras[h as usize].push(tx);
        }
    }
    let watch = WatchSet {
        hash160s: hash160s.into_iter().map(Hash160::from_stored).collect(),
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    };
    (watch, chain_with_extras(nblocks, &extras), txids)
}

/// The chain and watch set of `paid_chain` scanned by peers of `rates`, to
/// the end. Progress past a height means every payment in it was delivered:
/// progress becomes the saved marker. It never jumps when a peer leaves,
/// and nobody is banned except who forged. Returns the peers that left.
fn share_is_never_skipped(nblocks: u64, at: &[u64], rates: &[Rate], forged: &[usize]) -> Vec<bool> {
    const ADDRESSES: usize = 12;
    let (watch, blocks, txids) = paid_chain(nblocks, ADDRESSES as u8, at);
    let mut rs = RateScan::over(blocks, watch, rates);
    let mut seen = 0;
    let mut delivered: BTreeSet<Hash256> = BTreeSet::new();
    let mut left = 0;
    loop {
        let before = rs.scanner.progress().len();
        let done = rs.step();
        for ev in &rs.sink.0[seen..] {
            match ev {
                ScanEvent::Tx { tx, .. } => {
                    delivered.insert(tx.txid());
                }
                ScanEvent::Progress { height } => {
                    let Some(k) = at.iter().position(|h| h == height) else {
                        continue;
                    };
                    let missing = txids[k * ADDRESSES..][..ADDRESSES]
                        .iter()
                        .filter(|t| !delivered.contains(*t))
                        .count();
                    assert_eq!(
                        missing,
                        0,
                        "{missing} payments at height {height} never seen, progress at {} s, {rates:?}",
                        rs.secs()
                    );
                }
                _ => {}
            }
        }
        seen = rs.sink.0.len();
        let gone = (0..rates.len())
            .filter(|&i| rs.scanner.banned_until(i).is_some() || rs.gone()[i])
            .count();
        if gone > left {
            left = gone;
            assert!(
                rs.scanner.progress().len() <= before + 1,
                "progress jumped from {before} to {} when a peer left, {rates:?}",
                rs.scanner.progress().len()
            );
        }
        if done {
            break;
        }
        assert!(rs.secs() < 400.0, "the scan goes on, {rates:?}");
    }
    assert_eq!(progress_of(&rs.sink), (0..nblocks).collect::<BTreeSet<_>>());
    assert_eq!(
        rs.scanner.bans().map(|(i, _)| i).collect::<Vec<_>>(),
        forged,
        "{rates:?}"
    );
    (0..rates.len())
        .map(|i| rs.scanner.banned_until(i).is_some() || rs.gone()[i])
        .collect()
}

/// A retired peer's share moves to the others, so a height counts as
/// scanned only when they have looked at it AGAIN with the share in their
/// filters: not the heights they had confirmed before (100 and 700), and
/// not those they had only been asked for (1,100 and 1,800), whose answers
/// were computed under the old filters. Stall, death, ban and lag alike.
#[test]
fn a_retired_peers_share_is_scanned_again_before_progress() {
    let at = [100, 700, 1100, 1800, 2300];
    let silent = ends(0, End::Silent);
    for (rates, forged) in [
        (vec![FAST, FAST, silent], vec![]),
        (vec![FAST, FAST, ends(900, End::Dies)], vec![]),
        (vec![FAST, FAST, ends(900, End::Forges)], vec![2]),
        (vec![FAST, FAST, slow(70)], vec![]),
    ] {
        let left = share_is_never_skipped(2500, &at, &rates, &forged);
        // A session that closed by itself is not disconnected.
        assert!(!left[0] && !left[1], "the fast peers stay");
    }
}

/// The same when a second peer goes while the survivors still owe answers
/// from before the first one went.
#[test]
fn a_second_peer_leaving_at_once_skips_nothing() {
    let at = [100, 700, 1100, 1800, 2300];
    let silent = ends(0, End::Silent);
    for (rates, forged) in [
        (vec![FAST, silent, FAST, silent], vec![]),
        (vec![FAST, FAST, silent, ends(1100, End::Dies)], vec![]),
        (
            vec![FAST, FAST, ends(800, End::Forges), ends(900, End::Forges)],
            vec![2, 3],
        ),
    ] {
        share_is_never_skipped(2500, &at, &rates, &forged);
    }
}

/// What a retired peer had already sent is dropped: it is no reason to ban
/// it (its requests are void, so its blocks would look unasked for).
#[test]
fn what_a_retired_peer_still_sends_is_dropped() {
    let rates = [
        FAST,
        FAST,
        Rate {
            end: End::TalksOn,
            ..slow(70)
        },
    ];
    let left = share_is_never_skipped(1000, &[100, 900], &rates, &[]);
    assert_eq!(left, [false, false, true], "retired for lagging");
}

/// The last window of a pass: the peer goes when only it still owes, and
/// the minted-outpoint pass, the defence and the audit follow.
#[test]
fn a_peer_leaving_at_the_end_of_the_pass_skips_nothing() {
    for end in [End::Silent, End::Dies, End::Forges] {
        let rates = [FAST, FAST, ends(300, end)];
        let forged: &[usize] = if end == End::Forges { &[2] } else { &[] };
        share_is_never_skipped(600, &[250, 350, 550], &rates, forged);
    }
}

/// A peer that answered all it was asked for and then closes owes nothing,
/// so nothing notices it until the next request: that one must not go out
/// without its share.
#[test]
fn a_peer_that_closes_owing_nothing_takes_no_share_with_it() {
    let others = Rate {
        fast_after_ms: 20_200,
        ..slow(45)
    };
    let rates = [others, others, ends(2000, End::Dies)];
    share_is_never_skipped(2500, &[2050, 2400], &rates, &[]);
}

/// A [`FilterPeer`] that keeps one tx back until it is asked for blocks of
/// the second pass.
struct LatePeer {
    inner: FilterPeer,
    late: Hash256,
    kept: Option<ScanMessage>,
    requests: usize,
}

impl ScanPeer for LatePeer {
    fn load_filter(&mut self, filter: &BloomFilter) -> Result<(), rl_spv::scan::PeerError> {
        self.inner.load_filter(filter)
    }
    fn request_filtered_blocks(&mut self, heights: &[u64]) -> Result<(), rl_spv::scan::PeerError> {
        self.requests += 1;
        // Six batches in the main pass; the next request is the second's.
        if self.requests == 7
            && let Some(msg) = self.kept.take()
        {
            self.inner.queue.push_back(msg);
        }
        self.inner.request_filtered_blocks(heights)
    }
    fn request_txs(&mut self, txids: &[Hash256]) -> Result<(), rl_spv::scan::PeerError> {
        self.inner.request_txs(txids)
    }
    fn add_elements(&mut self, items: &[Vec<u8>]) -> Result<(), rl_spv::scan::PeerError> {
        self.inner.add_elements(items)
    }
    fn next_message(&mut self) -> Option<ScanMessage> {
        match self.inner.next_message()? {
            ScanMessage::Tx(tx) if tx.txid() == self.late && self.requests < 7 => {
                self.kept = Some(ScanMessage::Tx(tx));
                None
            }
            msg => Some(msg),
        }
    }
    fn exhausted(&self) -> bool {
        false
    }
}

/// A tx no peer delivered in the main pass comes at the start of the second
/// one, whose window has not reached its block yet: the block is not done
/// by that, and the pass goes through.
#[test]
fn a_withheld_tx_that_comes_late_does_not_stop_the_next_pass() {
    let n = 3000;
    let (watch, blocks, txids) = paid_chain(n, 1, &[100, 2900]);
    let peers: Vec<Box<dyn ScanPeer>> = (0..2)
        .map(|_| {
            Box::new(LatePeer {
                inner: FilterPeer::new(blocks.clone()).0,
                late: txids[1],
                kept: None,
                requests: 0,
            }) as Box<dyn ScanPeer>
        })
        .collect();
    let steps = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let t = Arc::clone(&steps);
    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&blocks),
        peers,
        watch,
        PART_KEY,
        StdRng::seed_from_u64(7),
        // P6-X120: these are live peers, so the tx is given up on the clock:
        // 100 ms per step.
        Box::new(move || NOW + (t.load(Ordering::Relaxed) / 10) as u32),
        0,
        ScanControl::default(),
    )
    .unwrap();
    let mut sink = VecSink::default();
    let mut given_up = Vec::new();
    while !scanner.step(&mut sink).unwrap() {
        assert!(steps.fetch_add(1, Ordering::Relaxed) < 10_000, "it ends");
        given_up.extend(scanner.withheld().iter().copied());
    }
    given_up.dedup();
    assert_eq!(given_up, [(txids[1], 2900)], "given up first");
    assert!(scanner.withheld().is_empty(), "and not withheld in the end");
    let seen: BTreeSet<Hash256> = sink
        .0
        .iter()
        .filter_map(|e| match e {
            ScanEvent::Tx { tx, .. } => Some(tx.txid()),
            _ => None,
        })
        .collect();
    assert_eq!(seen, txids.into_iter().collect(), "it came after all");
}

// --------------------------------------------------------------------
// P6-F013 — quiet rounds: no walk, wake on the shared session inbox
// --------------------------------------------------------------------

/// One event as a multiset key: a run's EVENT MULTISET (what happened, not
/// in which order) is what must be identical across delivery schedules —
/// the finding's check that the fix changed nothing but the cadence.
fn event_key(ev: &ScanEvent) -> String {
    match ev {
        ScanEvent::Tx { height, .. } => format!("Tx@{height}"),
        ScanEvent::Progress { height } => format!("P{height}"),
        ScanEvent::Warning { message } => format!("W|{message}"),
        ScanEvent::Done => "Done".to_owned(),
    }
}

fn event_multiset(events: &[ScanEvent]) -> std::collections::BTreeMap<String, usize> {
    let mut m = std::collections::BTreeMap::new();
    for ev in events {
        *m.entry(event_key(ev)).or_insert(0) += 1;
    }
    m
}

/// One feeder thread per peer — the scripted version of a peer's TCP worker
/// (finding 013 item 2): it watches the peer's request log and pushes the
/// merkleblock for every requested height into the session's SHARED inbox,
/// tagged with that peer's index. A few blocks are held back briefly
/// (round-trip jitter) so the scanner's quiet branch genuinely waits for
/// deliveries instead of running ahead of them.
fn spawn_feeders(
    blocks: Arc<Vec<Block>>,
    logs: &[Arc<Mutex<PeerLog>>],
    inbox: Arc<rl_spv::scan::tcp::BoundedInbox>,
) -> (
    Vec<std::thread::JoinHandle<()>>,
    Arc<std::sync::atomic::AtomicBool>,
) {
    // The feeders must outlive the last REQUEST GROWTH, not just pass 1:
    // the defence and audit passes re-request batches after every height
    // was already requested once, so an idle-for-500-ms exit would kill
    // the feeder mid-scan and livelock the quiet branch (no messages,
    // nothing left to request). The test sets the stop flag after
    // `run` returns; until then a feeder idles at 1 ms.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let handles: Vec<std::thread::JoinHandle<()>> = logs
        .iter()
        .enumerate()
        .map(|(i, log)| {
            let log = Arc::clone(log);
            let blocks = Arc::clone(&blocks);
            let inbox = Arc::clone(&inbox);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut served = 0usize;
                loop {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let n = log.lock().unwrap().requested.len();
                    if n > served {
                        let batches = log.lock().unwrap().requested[served..].to_vec();
                        // Match against the filter as held at this moment —
                        // the same rule as FilterPeer (a later `filteradd`
                        // re-reads the newest load).
                        let filter = log
                            .lock()
                            .unwrap()
                            .filters
                            .last()
                            .and_then(|bytes| BloomFilter::from_bytes(bytes).ok());
                        for batch in &batches {
                            for &h in batch {
                                if h % 7 == 0 {
                                    // the peer's round-trip: the scanner's
                                    // quiet branch waits on the inbox for it
                                    std::thread::sleep(Duration::from_micros(300));
                                }
                                let block = &blocks[h as usize];
                                let matched: Vec<usize> = filter
                                    .as_ref()
                                    .map(|f| {
                                        block
                                            .txs
                                            .iter()
                                            .enumerate()
                                            .filter(|(_, tx)| filter_matches(f, tx))
                                            .map(|(idx, _)| idx)
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                inbox.send((
                                    i,
                                    ScanMessage::MerkleBlock(merkleblock(block, &matched)),
                                ));
                                for idx in &matched {
                                    inbox.send((i, ScanMessage::Tx(block.txs[*idx].clone())));
                                }
                            }
                        }
                        served = n;
                    } else {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            })
        })
        .collect();
    (handles, stop)
}

/// Finding 013 items 1 + 4, and its first check: a scripted 200,000-height
/// scan performs ZERO O(heights) quiet walks. Before the fix the quiet
/// branch walked `mask` (every height of the pass) on every quiet round —
/// thousands of walks here; after, the branch reads the open-height counter
/// and the debug-build agreement walk only fires while the pass is small
/// enough that the walk is cheap (`OPEN_WALK_MAX`), so a full-scale pass
/// stays at zero walks and zero walk nanoseconds.
#[test]
fn full_scale_quiet_rounds_do_not_walk_heights() {
    const N: u64 = 200_000;
    let blocks = Arc::new(build_chain(N));
    let mut peers: Vec<Box<dyn ScanPeer>> = Vec::new();
    let mut logs: Vec<Arc<Mutex<PeerLog>>> = Vec::new();
    for _ in 0..4 {
        let (p, l) = InboxPeer::new();
        peers.push(Box::new(p));
        logs.push(l);
    }
    let inbox = rl_spv::scan::tcp::session_inbound();
    let mut scanner = TestScanner::new(
        mem_headers(&blocks),
        peers,
        watch_set(),
        PART_KEY,
        StdRng::seed_from_u64(42),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
    )
    .unwrap()
    .attach_inbound(Arc::clone(&inbox));

    let mut sink = VecSink::default();
    let (feeders, feed_stop) = spawn_feeders(blocks, &logs, inbox);
    let t0 = Instant::now();
    scanner.run(&mut sink).unwrap();
    let wall = t0.elapsed();
    feed_stop.store(true, Ordering::Relaxed);
    for f in feeders {
        f.join().unwrap();
    }

    assert_eq!(scanner.open_heights(), 0, "no open heights at the end");
    assert_eq!(
        scanner.quiet_walks(),
        0,
        "a full-scale pass must not walk the mask (wall {wall:?})"
    );
    assert_eq!(scanner.quiet_walk_ns(), 0, "no walk time either");
    let progress: BTreeSet<u64> = sink
        .0
        .iter()
        .filter_map(|e| match e {
            ScanEvent::Progress { height } => Some(*height),
            _ => None,
        })
        .collect();
    assert_eq!(
        progress,
        (0..N).collect::<BTreeSet<_>>(),
        "every height exactly once"
    );
    assert!(
        sink.0.iter().any(|e| matches!(e, ScanEvent::Done)),
        "the run reports Done"
    );
}

/// Finding 013's second check: the event multiset of a scripted run is
/// identical before and after — here verified within one tree by two
/// delivery schedules for the same chain: eager in-memory peers (the old
/// path, no inbox) vs the shared-inbox feed (the new production path).
/// The fix must change cadence, not events.
#[test]
fn inbox_feed_event_multiset_matches_eager_peers() {
    const N: u64 = 20_000;
    let blocks = Arc::new(build_chain(N));

    // Schedule 1: eager peers, no shared inbox (the pre-fix path).
    let mut eager: Vec<Box<dyn ScanPeer>> = Vec::new();
    for _ in 0..4 {
        let (p, _) = FilterPeer::new((Arc::clone(&blocks)).as_slice().to_vec());
        eager.push(Box::new(p));
    }
    let mut scanner = TestScanner::new(
        mem_headers(&blocks),
        eager,
        watch_set(),
        PART_KEY,
        StdRng::seed_from_u64(42),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
    )
    .unwrap();
    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();
    let eager_events = sink.0.clone();

    // Schedule 2: the shared-inbox feed (peers deliver through the
    // bounded channel their TCP workers use in production).
    let mut fed: Vec<Box<dyn ScanPeer>> = Vec::new();
    let mut logs: Vec<Arc<Mutex<PeerLog>>> = Vec::new();
    for _ in 0..4 {
        let (p, l) = InboxPeer::new();
        fed.push(Box::new(p));
        logs.push(l);
    }
    let inbox = rl_spv::scan::tcp::session_inbound();
    let mut scanner = TestScanner::new(
        mem_headers(&blocks),
        fed,
        watch_set(),
        PART_KEY,
        StdRng::seed_from_u64(42),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
    )
    .unwrap()
    .attach_inbound(Arc::clone(&inbox));
    let mut sink = VecSink::default();
    let (feeders, feed_stop) = spawn_feeders(blocks, &logs, inbox);
    scanner.run(&mut sink).unwrap();
    feed_stop.store(true, Ordering::Relaxed);
    for f in feeders {
        f.join().unwrap();
    }

    assert_eq!(
        event_multiset(&sink.0),
        event_multiset(&eager_events),
        "the event multiset must not depend on the delivery schedule"
    );
}

/// Finding 013 item 2: a quiet round BLOCKS on the session's shared inbox
/// (a `recv_timeout` for one beat) instead of sleeping the beat through.
/// A delivery arriving mid-wake wakes the scanner early; the message is
/// staged and consumed in the next round, so the per-peer fairness (one
/// message per peer per round) and the per-height event order are intact.
#[test]
fn quiet_round_wakes_on_an_inbound_message() {
    let blocks = build_chain(2000);
    // The quiet round's beat (scanner.rs `wait_quiet`).
    let beat = Duration::from_millis(10);
    // P6-V42 (finding 070 item 6): the wake is judged against that fixed
    // beat, best of WAKE_TRIES fresh scanners, not one run against 50 ms.
    // A round that SLEPT its beat can never come back under the beat, so
    // no try passes; a round that wakes on the delivery comes back at
    // ~beat/4 plus scheduling, and one unstalled try is enough. Every
    // try's times are printed.
    const WAKE_TRIES: usize = 10;
    let fresh = || {
        // Two peers: the scanner refuses to run on fewer than
        // MIN_SCAN_PEERS (2). Every live peer requests every batch, so a
        // height's mask carries a bit per peer and it completes only when
        // all of them confirmed it.
        let (p0, l0) = InboxPeer::new();
        let (p1, l1) = InboxPeer::new();
        let inbox = rl_spv::scan::tcp::session_inbound();
        let scanner = TestScanner::new(
            mem_headers(&blocks),
            vec![Box::new(p0), Box::new(p1)],
            watch_set(),
            PART_KEY,
            StdRng::seed_from_u64(7),
            Box::new(|| NOW),
            0,
            ScanControl::default(),
        )
        .unwrap()
        .attach_inbound(Arc::clone(&inbox));
        (scanner, inbox, l0, l1)
    };
    let mut tries = Vec::new();
    let mut woke = None;
    for attempt in 0..WAKE_TRIES {
        let (mut scanner, inbox, l0, l1) = fresh();
        let mut sink = VecSink::default();

        // The constructor already requested every batch (each peer's share
        // fits under the inflight cap), the peers' queues are empty, and
        // 2000 heights are open: the next round is quiet. With the inbox
        // empty it pays the full beat.
        let t0 = Instant::now();
        assert!(!scanner.step(&mut sink).unwrap(), "the scan continues");
        let empty_beat = t0.elapsed();
        assert!(
            empty_beat >= Duration::from_millis(9),
            "an empty quiet round must cost a full beat: {empty_beat:?}"
        );

        // Deliveries land mid-wake — both peers' workers pushing their
        // copies of height 5 onto the shared channel, tagged with the peer
        // index (one message per session, back to back).
        let mb0 = merkleblock(&blocks[5], &[]);
        let mb1 = merkleblock(&blocks[5], &[]);
        let sender_inbox = Arc::clone(&inbox);
        let sender = std::thread::spawn(move || {
            std::thread::sleep(beat / 4);
            sender_inbox.send((0, ScanMessage::MerkleBlock(mb0)));
            sender_inbox.send((1, ScanMessage::MerkleBlock(mb1)));
        });
        let t1 = Instant::now();
        assert!(!scanner.step(&mut sink).unwrap(), "the scan continues");
        let woken = t1.elapsed();
        sender.join().unwrap();
        eprintln!(
            "wake try {attempt}: empty round {empty_beat:?}, woken {woken:?} (beat {beat:?})"
        );
        tries.push(woken);
        if woken < beat {
            woke = Some((scanner, sink, l0, l1));
            break;
        }
    }
    let Some((mut scanner, mut sink, _l0, _l1)) = woke else {
        panic!(
            "a message must wake the quiet round before its {beat:?} beat runs out \
             in at least one of {WAKE_TRIES} tries: {tries:?}"
        );
    };

    // The staged messages confirm height 5 on the following rounds
    // (one message per peer per round: both confirmations land within
    // the next two rounds at the latest — no delivery is lost in the
    // wake, and the per-height event order is intact).
    for _ in 0..4 {
        scanner.step(&mut sink).unwrap();
        let done_now = sink
            .0
            .iter()
            .any(|e| matches!(e, ScanEvent::Progress { height: 5 }));
        if done_now {
            break;
        }
    }
    let progress: BTreeSet<u64> = sink
        .0
        .iter()
        .filter_map(|e| match e {
            ScanEvent::Progress { height } => Some(*height),
            _ => None,
        })
        .collect();
    assert!(
        progress.contains(&5),
        "the woken merkleblocks confirm height 5"
    );
}

/// P6-F013 review fix: the per-peer staging is bounded by the inbox's
/// capacity. One round drains at most that many messages and the rest stay
/// in the inbox, so a full inbox pushes back into TCP. Before the fix a
/// round moved the whole inbox into unbounded staging.
#[test]
fn inbox_drain_stops_at_the_staging_bound() {
    const CAP: usize = 8;
    let blocks = build_chain(50);
    let mut peers: Vec<Box<dyn ScanPeer>> = Vec::new();
    for _ in 0..3 {
        let (p, _log) = InboxPeer::new();
        peers.push(Box::new(p));
    }
    let inbox = Arc::new(rl_spv::scan::tcp::BoundedInbox::new(CAP));
    let mut scanner = TestScanner::new(
        mem_headers(&blocks),
        peers,
        watch_set(),
        PART_KEY,
        StdRng::seed_from_u64(7),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
    )
    .unwrap()
    .attach_inbound(Arc::clone(&inbox));
    let mut sink = VecSink::default();

    // An empty `inv` is ignored by the scanner but still takes the peer's
    // one message of the round.
    for _ in 0..CAP {
        inbox.send((0, ScanMessage::Inv(Vec::new())));
    }
    scanner.step(&mut sink).unwrap();
    assert_eq!(
        inbox.len(),
        0,
        "the round drains the inbox while the staging has room"
    );
    assert_eq!(
        scanner.staged_inbound(),
        CAP - 1,
        "one of peer 0's messages was consumed"
    );

    for _ in 0..CAP {
        inbox.send((0, ScanMessage::Inv(Vec::new())));
    }
    scanner.step(&mut sink).unwrap();
    assert_eq!(
        scanner.staged_inbound(),
        CAP - 1,
        "the staging refilled to the bound, minus the round's message"
    );
    assert_eq!(inbox.len(), CAP - 1, "the rest waits in the inbox");
}

/// P6-F013 review fix: a banned peer's inbox messages are dropped, not
/// staged. The round skips a banned peer, so staged messages would only
/// pile up (a banned flooder used to grow the staging without limit).
#[test]
fn banned_peer_inbox_messages_are_dropped() {
    let blocks = build_chain(50);
    let mut peers: Vec<Box<dyn ScanPeer>> = Vec::new();
    for _ in 0..3 {
        let (p, _log) = InboxPeer::new();
        peers.push(Box::new(p));
    }
    let inbox = Arc::new(rl_spv::scan::tcp::BoundedInbox::new(64));
    let mut scanner = TestScanner::new(
        mem_headers(&blocks),
        peers,
        watch_set(),
        PART_KEY,
        StdRng::seed_from_u64(8),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
    )
    .unwrap()
    .attach_inbound(Arc::clone(&inbox));
    let mut sink = VecSink::default();

    inbox.send((
        0,
        ScanMessage::MerkleBlock(corrupt(merkleblock(&blocks[0], &[]))),
    ));
    scanner.step(&mut sink).unwrap();
    assert_eq!(
        scanner.banned_until(0),
        Some(NOW + BAN_DURATION_SECS),
        "the forger is banned"
    );

    for _ in 0..10 {
        inbox.send((0, ScanMessage::Inv(Vec::new())));
    }
    inbox.send((1, ScanMessage::Inv(Vec::new())));
    scanner.step(&mut sink).unwrap();
    assert_eq!(inbox.len(), 0, "the round drained the inbox");
    assert_eq!(
        scanner.staged_inbound(),
        0,
        "peer 0's messages were dropped and peer 1's one was consumed"
    );
}

// --------------------------------------------------------------------
// P6-X120 — a live session has time for a txid it owes: an empty inbox
// only says that the next frame is not here yet
// --------------------------------------------------------------------

/// A message, and when (on the test's clock, ms) the peer sends it.
type Script = Vec<(u64, ScanMessage)>;

/// A live session that sends its script, whatever it is asked.
struct TimedPeer {
    log: Arc<Mutex<PeerLog>>,
    clock_ms: Arc<std::sync::atomic::AtomicU64>,
    script: std::collections::VecDeque<(u64, ScanMessage)>,
    /// The session closes then.
    closes_ms: u64,
    disconnected: bool,
}

impl ScanPeer for TimedPeer {
    fn load_filter(&mut self, _filter: &BloomFilter) -> Result<(), rl_spv::scan::PeerError> {
        Ok(())
    }
    fn request_filtered_blocks(&mut self, _hs: &[u64]) -> Result<(), rl_spv::scan::PeerError> {
        Ok(())
    }
    fn request_txs(&mut self, txids: &[Hash256]) -> Result<(), rl_spv::scan::PeerError> {
        self.log.lock().unwrap().requested_txs.push(txids.to_vec());
        Ok(())
    }
    fn add_elements(&mut self, _items: &[Vec<u8>]) -> Result<(), rl_spv::scan::PeerError> {
        Ok(())
    }
    fn next_message(&mut self) -> Option<ScanMessage> {
        let now = self.clock_ms.load(Ordering::Relaxed);
        let due = self.script.front().is_some_and(|(at, _)| *at <= now);
        if !due || self.dead() {
            return None;
        }
        self.script.pop_front().map(|(_, msg)| msg)
    }
    fn exhausted(&self) -> bool {
        self.disconnected || self.clock_ms.load(Ordering::Relaxed) >= self.closes_ms
    }
    fn dead(&self) -> bool {
        self.exhausted()
    }
    fn disconnect(&mut self) {
        self.disconnected = true;
        self.log.lock().unwrap().disconnected = true;
    }
}

/// The merkleblock of height `h` at `at` ms, matching `matched`.
fn mb_at(at: u64, blocks: &[Block], h: u64, matched: &[usize]) -> (u64, ScanMessage) {
    let mb = merkleblock(&blocks[h as usize], matched);
    (at, ScanMessage::MerkleBlock(mb))
}

/// Every block at 0 ms, matching the first tx of height `lists`.
fn all_blocks(blocks: &[Block], lists: Option<u64>) -> Script {
    (0..blocks.len() as u64)
        .map(|h| mb_at(0, blocks, h, matched_at(h, lists.unwrap_or(u64::MAX))))
        .collect()
}

/// A scanner over [`TimedPeer`]s, 50 ms a step.
struct TimedScan {
    scanner: TestScanner,
    clock_ms: Arc<std::sync::atomic::AtomicU64>,
    logs: Vec<Arc<Mutex<PeerLog>>>,
    sink: VecSink,
}

impl TimedScan {
    fn new(blocks: &[Block], scripts: Vec<Script>) -> Self {
        let scripts = scripts.into_iter().map(|s| (s, u64::MAX)).collect();
        Self::closing(blocks, scripts)
    }

    /// Each peer with the time its session closes.
    fn closing(blocks: &[Block], scripts: Vec<(Script, u64)>) -> Self {
        let clock_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let mut logs = Vec::new();
        let mut peers: Vec<Box<dyn ScanPeer>> = Vec::new();
        for (script, closes_ms) in scripts {
            let log = Arc::new(Mutex::new(PeerLog::default()));
            logs.push(Arc::clone(&log));
            peers.push(Box::new(TimedPeer {
                log,
                clock_ms: Arc::clone(&clock_ms),
                script: script.into(),
                closes_ms,
                disconnected: false,
            }));
        }
        let t = Arc::clone(&clock_ms);
        let scanner = TestScanner::new(
            mem_headers(blocks),
            peers,
            watch_set(),
            PART_KEY,
            StdRng::seed_from_u64(120),
            Box::new(move || NOW + (t.load(Ordering::Relaxed) / 1000) as u32),
            0,
            ScanControl::default(),
        )
        .unwrap();
        Self {
            scanner,
            clock_ms,
            logs,
            sink: VecSink::default(),
        }
    }

    /// Step up to `ms` on the test's clock.
    fn run_to(&mut self, ms: u64) {
        while self.clock_ms.load(Ordering::Relaxed) < ms {
            self.scanner.step(&mut self.sink).expect("the scan goes on");
            self.clock_ms.fetch_add(50, Ordering::Relaxed);
        }
    }

    /// Every txid asked for again: the peer asked, and the txid.
    fn asked(&self) -> Vec<(usize, Hash256)> {
        let mut out = Vec::new();
        for (i, log) in self.logs.iter().enumerate() {
            let log = log.lock().unwrap();
            out.extend(log.requested_txs.iter().flatten().map(|t| (i, *t)));
        }
        out
    }

    fn scanned(&self, h: u64) -> bool {
        self.scanner.progress().contains(&h)
    }

    fn delivered(&self, txid: Hash256) -> usize {
        let is = |e: &&ScanEvent| matches!(e, ScanEvent::Tx { tx, .. } if tx.txid() == txid);
        self.sink.0.iter().filter(is).count()
    }
}

/// The measured case: a merkleblock, nothing for a while, then its tx.
#[test]
fn x120_a_tx_behind_its_merkleblock_is_waited_for() {
    let blocks = build_chain(5);
    let tx = blocks[2].txs[0].clone();
    let mut a = all_blocks(&blocks, Some(2));
    a.push((2_000, ScanMessage::Tx(tx.clone())));
    let mut s = TimedScan::new(&blocks, vec![a, all_blocks(&blocks, None)]);
    let t0 = Instant::now();
    s.run_to(2_000);
    assert_eq!(s.asked(), [], "nobody is asked again");
    assert!(s.scanner.withheld().is_empty());
    assert!(!s.scanned(2) && s.scanned(1) && s.scanned(4));
    // 40 steps, of which 5 had something to do; a quiet one waits 10 ms.
    assert!(t0.elapsed() >= Duration::from_millis(300), "no busy loop");
    s.run_to(2_500);
    assert_eq!(s.delivered(tx.txid()), 1);
    assert!(s.scanned(2));
    assert_eq!(s.asked(), []);
    assert!(s.scanner.withheld().is_empty());
}

/// It never comes: one re-request after the grace, withheld after another,
/// and the height is done then. The peer's other blocks count meanwhile.
#[test]
fn x120_a_tx_that_never_comes_is_withheld_two_graces_later() {
    let blocks = build_chain(60);
    let txid = blocks[2].ids[0];
    let a = (0..60u64)
        .map(|h| {
            mb_at(
                if h < 5 { 0 } else { 100 * h },
                &blocks,
                h,
                matched_at(h, 2),
            )
        })
        .collect();
    let mut s = TimedScan::new(&blocks, vec![a, all_blocks(&blocks, None)]);
    s.run_to(2_900);
    assert_eq!(s.asked(), []);
    assert!(s.scanned(28) && !s.scanned(2), "its other blocks count");
    s.run_to(3_200);
    assert_eq!(s.asked(), [(1, txid)], "one re-request");
    s.run_to(5_900);
    assert!(s.scanner.withheld().is_empty(), "which has its own time");
    assert!(s.scanned(58) && !s.scanned(2));
    s.run_to(6_200);
    assert_eq!(s.asked(), [(1, txid)]);
    assert_eq!(s.scanner.withheld(), [(txid, 2)]);
    assert_eq!(
        *s.scanner.progress(),
        (0..60).collect::<BTreeSet<u64>>(),
        "all heights are done"
    );
}

/// Two peers list it and neither delivers: still one re-request and one
/// grace for it, whether a lister or a third peer is asked.
#[test]
fn x120_two_listers_still_give_the_rerequest_its_time() {
    let blocks = build_chain(5);
    let txid = blocks[2].ids[0];
    for (listers, asks) in [([0, 1], 1), ([1, 2], 0)] {
        let scripts = (0..3)
            .map(|i| all_blocks(&blocks, listers.contains(&i).then_some(2)))
            .collect();
        let mut s = TimedScan::new(&blocks, scripts);
        s.run_to(2_900);
        assert_eq!(s.asked(), [], "{listers:?}");
        s.run_to(5_900);
        assert_eq!(s.asked(), [(asks, txid)], "{listers:?}");
        assert!(
            s.scanner.withheld().is_empty() && !s.scanned(2),
            "{listers:?}"
        );
        s.run_to(6_300);
        assert_eq!(s.asked(), [(asks, txid)], "{listers:?}");
        assert_eq!(s.scanner.withheld(), [(txid, 2)], "{listers:?}");
        assert!(s.scanned(2), "{listers:?}");
    }
}

/// The time is the time the scanner listens: while the caller is busy
/// nothing is read. And a clock that is set back does not hold it up.
#[test]
fn x120_a_busy_caller_and_a_clock_set_back() {
    let blocks = build_chain(5);
    let tx = blocks[2].txs[0].clone();
    let mut a = all_blocks(&blocks, Some(2));
    a.push((10_500, ScanMessage::Tx(tx.clone())));
    let mut s = TimedScan::new(&blocks, vec![a, all_blocks(&blocks, None)]);
    s.run_to(500);
    s.clock_ms.store(10_000, Ordering::Relaxed); // booking a batch
    s.run_to(10_700);
    assert_eq!((s.asked(), s.delivered(tx.txid())), (vec![], 1));

    let scripts = vec![all_blocks(&blocks, Some(2)), all_blocks(&blocks, None)];
    let mut s = TimedScan::new(&blocks, scripts);
    s.clock_ms.store(3_600_000, Ordering::Relaxed);
    s.run_to(3_600_500);
    s.clock_ms.store(0, Ordering::Relaxed);
    s.run_to(4_200);
    assert_eq!(s.asked(), [(1, tx.txid())]);
}

/// A peer that dies inside the grace: another one is asked at once.
#[test]
fn x120_a_dead_peers_tx_is_asked_for_at_once() {
    let blocks = build_chain(5);
    let tx = blocks[2].txs[0].clone();
    let mut b = all_blocks(&blocks, None);
    b.push((1_500, ScanMessage::Tx(tx.clone())));
    let scripts = vec![
        (all_blocks(&blocks, Some(2)), 1_000),
        (b, u64::MAX),
        (all_blocks(&blocks, None), u64::MAX),
    ];
    let mut s = TimedScan::closing(&blocks, scripts);
    s.run_to(1_000);
    assert_eq!(s.asked(), [], "it lives");
    s.run_to(1_050); // one step
    assert_eq!(s.asked(), [(1, tx.txid())]);
    s.run_to(1_600);
    assert_eq!(s.delivered(tx.txid()), 1);
    assert!(s.scanned(2) && s.scanner.withheld().is_empty());
}

/// The stall rule's time stands: a peer silent after it listed a tx goes
/// ten seconds after its last block, not after its grace.
#[test]
fn x120_the_grace_moves_no_stall_clock() {
    let blocks = build_chain(20);
    let a = all_blocks(&blocks, Some(2)).into_iter().take(5).collect();
    let others = || all_blocks(&blocks, None);
    let mut s = TimedScan::new(&blocks, vec![a, others(), others()]);
    s.run_to(9_900);
    assert_eq!(s.asked().len(), 1, "the grace is over");
    assert!(!s.logs[0].lock().unwrap().disconnected);
    s.run_to(11_000);
    assert!(s.logs[0].lock().unwrap().disconnected);

    // A silent peer that is asked for the tx instead: ten seconds after that.
    let b = all_blocks(&blocks, None).into_iter().take(5).collect();
    let scripts = vec![all_blocks(&blocks, Some(2)), b, others()];
    let mut s = TimedScan::new(&blocks, scripts);
    s.run_to(12_000);
    assert_eq!(s.asked(), [(1, blocks[2].ids[0])]);
    assert!(!s.logs[1].lock().unwrap().disconnected);
    s.run_to(14_500);
    assert!(s.logs[1].lock().unwrap().disconnected);
}

/// Two matched txs at one height. The first is given up and then arrives
/// late; the height is not done until the second one is settled too. No
/// peer is ever silent here, so it is not about the grace.
#[test]
fn x120_a_late_delivery_is_not_counted_off_twice() {
    let blocks = build_chain(5);
    let txs = &blocks[2].txs;
    let noise = |from: u64, to: u64| {
        (from..to)
            .step_by(50)
            .map(|at| (at, ScanMessage::Inv(Vec::new())))
    };
    let mut a = vec![mb_at(0, &blocks, 2, &[0, 1])];
    a.push((50, ScanMessage::NotFound(txs[0].txid())));
    a.extend(noise(100, 500));
    a.push((500, ScanMessage::Tx(txs[0].clone())));
    a.extend(noise(550, 2_000));
    a.push((2_000, ScanMessage::Tx(txs[1].clone())));
    let mut b = vec![mb_at(0, &blocks, 2, &[])];
    b.extend(noise(50, 200));
    b.push((200, ScanMessage::NotFound(txs[0].txid())));
    b.extend(noise(250, 2_000));
    let mut s = TimedScan::new(&blocks, vec![a, b]);
    s.run_to(450);
    assert_eq!(s.scanner.withheld(), [(txs[0].txid(), 2)], "given up");
    s.run_to(1_900);
    assert_eq!(s.delivered(txs[0].txid()), 1, "late");
    assert!(!s.scanned(2), "the second tx is still owed");
    s.run_to(2_100);
    assert_eq!(s.delivered(txs[1].txid()), 1);
    assert!(s.scanned(2));
    assert!(s.scanner.withheld().is_empty());
}

/// A late delivery takes the tx off the list the next batch is closed with.
/// A batch closed before has its own copy (rl-core resolves that one).
#[test]
fn x120_a_late_delivery_leaves_the_withheld_list() {
    let blocks = build_chain(5);
    let tx = blocks[2].txs[0].clone();
    let mut a = all_blocks(&blocks, Some(2));
    a.push((100, ScanMessage::NotFound(tx.txid())));
    a.push((1_000, ScanMessage::Tx(tx.clone())));
    let mut b = all_blocks(&blocks, None);
    b.push((400, ScanMessage::NotFound(tx.txid())));
    let mut s = TimedScan::new(&blocks, vec![a, b]);
    s.run_to(900);
    let closed_before = s.scanner.withheld().to_vec();
    assert_eq!(closed_before, [(tx.txid(), 2)], "`notfound` needs no grace");
    assert!(s.scanned(2));
    s.run_to(1_200);
    assert_eq!(s.delivered(tx.txid()), 1);
    assert!(
        s.scanner.withheld().is_empty(),
        "closed after: not withheld"
    );
    assert_eq!(closed_before, [(tx.txid(), 2)]);
}

/// A tx was given up, then a third peer lists it too and is banned before
/// it can deliver. The tx stays settled: listed again by the block's next
/// answers, it does not hold the height for good.
#[test]
fn x120_a_peer_leaving_with_a_tx_already_given_up_holds_no_height() {
    let blocks = build_chain(5);
    let txid = blocks[2].ids[0];
    let again = |at: u64, lists: Option<u64>| {
        let later = all_blocks(&blocks, lists).into_iter();
        later.map(move |(_, msg)| (at, msg)).collect::<Script>()
    };
    let mut a = all_blocks(&blocks, Some(2));
    a.push((100, ScanMessage::NotFound(txid)));
    a.extend(again(2_000, Some(2)));
    let mut b = all_blocks(&blocks, None);
    b.push((400, ScanMessage::NotFound(txid)));
    b.extend(again(2_000, None));
    let forged = corrupt(merkleblock(&blocks[3], &[]));
    let c = vec![
        mb_at(1_000, &blocks, 2, &[0]),
        (1_000, ScanMessage::MerkleBlock(forged)),
    ];
    // What the fourth was asked before the ban, and again after it.
    let mut d = again(1_500, None);
    d.extend(again(2_000, None));
    let mut s = TimedScan::new(&blocks, vec![a, b, c, d]);
    s.run_to(900);
    assert_eq!(s.scanner.withheld(), [(txid, 2)], "given up");
    s.run_to(1_200);
    assert!(s.scanner.banned_until(2).is_some());
    s.run_to(9_000);
    assert_eq!(
        *s.scanner.progress(),
        (0..5).collect::<BTreeSet<u64>>(),
        "every height is done"
    );
    assert_eq!(s.scanner.withheld(), [(txid, 2)]);
}

/// A [`FilterPeer`] that keeps quiet about `txid` (it is in no proof of it)
/// up to its filter load number `lists_from`, then lists it and sends it
/// `late_ms` later.
struct HoldPeer {
    inner: FilterPeer,
    clock_ms: Arc<std::sync::atomic::AtomicU64>,
    txid: Hash256,
    lists_from: usize,
    late_ms: u64,
    held: Option<(u64, ScanMessage)>,
}

impl ScanPeer for HoldPeer {
    fn load_filter(&mut self, filter: &BloomFilter) -> Result<(), rl_spv::scan::PeerError> {
        self.inner.load_filter(filter)
    }
    fn request_filtered_blocks(&mut self, heights: &[u64]) -> Result<(), rl_spv::scan::PeerError> {
        let lists = self.inner.log.lock().unwrap().filters.len() >= self.lists_from;
        for &h in heights {
            let block = self.inner.chain[h as usize].clone();
            let filter = self.inner.filter.as_ref().unwrap();
            let matched: Vec<usize> = (0..block.txs.len())
                .filter(|&i| filter_matches(filter, &block.txs[i]))
                .filter(|&i| lists || block.ids[i] != self.txid)
                .collect();
            let mb = merkleblock(&block, &matched);
            self.inner.queue.push_back(ScanMessage::MerkleBlock(mb));
            for &i in &matched {
                let msg = ScanMessage::Tx(block.txs[i].clone());
                if block.ids[i] == self.txid {
                    let now = self.clock_ms.load(Ordering::Relaxed);
                    self.held = Some((now.saturating_add(self.late_ms), msg));
                } else {
                    self.inner.queue.push_back(msg);
                }
            }
        }
        Ok(())
    }
    fn request_txs(&mut self, txids: &[Hash256]) -> Result<(), rl_spv::scan::PeerError> {
        self.inner.request_txs(txids)
    }
    fn add_elements(&mut self, items: &[Vec<u8>]) -> Result<(), rl_spv::scan::PeerError> {
        self.inner.add_elements(items)
    }
    fn next_message(&mut self) -> Option<ScanMessage> {
        let now = self.clock_ms.load(Ordering::Relaxed);
        if let Some((_, msg)) = self.held.take_if(|(at, _)| *at <= now) {
            return Some(msg);
        }
        self.inner.next_message()
    }
    fn exhausted(&self) -> bool {
        false
    }
}

/// The scan of a chain in which one payment shows up first in filter load
/// `lists_from` (2 = the defence, 3 = the audit) and is sent `late_ms` later,
/// to the end: how long it took, its warnings, whether the payment was
/// delivered, what is withheld and how often it was asked for again.
fn scan_with_a_late_match(
    lists_from: usize,
    late_ms: u64,
) -> (u64, Vec<String>, bool, Vec<(Hash256, u64)>, usize) {
    let (watch, blocks, txids) = paid_chain(30, 1, &[10]);
    let clock_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut logs = Vec::new();
    let mut peers: Vec<Box<dyn ScanPeer>> = Vec::new();
    for _ in 0..2 {
        let (inner, log) = FilterPeer::new(blocks.clone());
        logs.push(log);
        peers.push(Box::new(HoldPeer {
            inner,
            clock_ms: Arc::clone(&clock_ms),
            txid: txids[0],
            lists_from,
            late_ms,
            held: None,
        }));
    }
    let t = Arc::clone(&clock_ms);
    let mut scanner = TestScanner::new(
        mem_headers(&blocks),
        peers,
        watch,
        PART_KEY,
        StdRng::seed_from_u64(121),
        Box::new(move || NOW + (t.load(Ordering::Relaxed) / 1000) as u32),
        0,
        ScanControl::default(),
    )
    .unwrap();
    let mut sink = VecSink::default();
    while !scanner.step(&mut sink).expect("the scan goes on") {
        let ms = clock_ms.fetch_add(50, Ordering::Relaxed);
        assert!(ms < 60_000, "the scan ends");
    }
    let mut warnings = Vec::new();
    let mut seen = false;
    for ev in &sink.0 {
        match ev {
            ScanEvent::Warning { message } => warnings.push(message.clone()),
            ScanEvent::Tx { tx, .. } => seen |= tx.txid() == txids[0],
            _ => {}
        }
    }
    let asked = logs
        .iter()
        .map(|l| l.lock().unwrap().requested_txs.len())
        .sum();
    (
        clock_ms.load(Ordering::Relaxed),
        warnings,
        seen,
        scanner.withheld().to_vec(),
        asked,
    )
}

/// A match the defence or the audit finds first, whose tx comes inside the
/// grace: the pass waits for it, so it is judged in that pass. One that
/// never comes holds the pass for two graces at most.
#[test]
fn x120_the_defence_and_the_audit_wait_for_a_tx() {
    for (load, judged) in [(2, "defence: peer"), (3, "audit: peer")] {
        let (ms, warnings, seen, withheld, asked) = scan_with_a_late_match(load, 2_000);
        assert!(seen && withheld.is_empty() && asked == 0, "{judged}");
        assert!(
            warnings.iter().any(|w| w.starts_with(judged)),
            "{judged}: {warnings:?}"
        );
        assert!((2_000..10_000).contains(&ms), "{judged}: {ms} ms");

        let (ms, warnings, seen, withheld, asked) = scan_with_a_late_match(load, u64::MAX);
        assert!(!seen && withheld.len() == 1 && asked == 1, "{judged}");
        assert!(warnings.is_empty(), "{judged}: {warnings:?}");
        assert!((6_000..20_000).contains(&ms), "{judged}: {ms} ms");
    }
}

/// P6-X162: the id that arrives with the transaction — hashed once on the
/// wire bytes by the peer entry — rides the delivered event and equals
/// what `txid()` would recompute (the decoder consumed exactly those
/// bytes and they are canonical). A plain `Tx` message (no carried id)
/// still delivers, falling back to a re-hash in the scanner.
#[test]
fn x162_the_carried_id_rides_the_delivered_event() {
    let blocks = build_chain(3);
    let tx = blocks[1].txs[0].clone();

    // What the wire entry computes: SHA256d of the exact bytes received,
    // once — here the canonical serialization of the same tx.
    let mut e = Encoder::new();
    tx.encode(&mut e).unwrap();
    let carried = Hash256::of(&e.finish());

    let (a, _) = MemPeer::new();
    let (b, _) = MemPeer::new();
    let mut a = a;
    let mut b = b;
    for h in 0..3u64 {
        let matched: &[usize] = if h == 1 { &[0] } else { &[] };
        a.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            matched,
        )));
        if h == 1 {
            a.enqueue(ScanMessage::TxWithId {
                tx: tx.clone(),
                txid: carried,
            });
        }
        b.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
    }
    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b)],
        watch_set(),
        PART_KEY,
        StdRng::seed_from_u64(1),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
    )
    .unwrap();

    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();

    let (got_tx, got_id) = sink
        .0
        .iter()
        .find_map(|e| match e {
            ScanEvent::Tx { tx, txid, .. } => Some((tx.clone(), *txid)),
            _ => None,
        })
        .expect("the matched tx is delivered");
    assert_eq!(got_tx, tx);
    // The event carries the id computed on arrival — not a recomputation.
    assert_eq!(got_id, carried);
    assert_eq!(got_id, got_tx.txid());
}

/// P6-X162: a `Tx` message with no carried id (test peers, cold paths)
/// still delivers — the scanner falls back to computing the id itself.
#[test]
fn x162_a_plain_tx_message_still_delivers() {
    let blocks = build_chain(3);
    let tx = blocks[1].txs[0].clone();

    let (a, _) = MemPeer::new();
    let (b, _) = MemPeer::new();
    let mut a = a;
    let mut b = b;
    for h in 0..3u64 {
        let matched: &[usize] = if h == 1 { &[0] } else { &[] };
        a.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            matched,
        )));
        if h == 1 {
            a.enqueue(ScanMessage::Tx(tx.clone()));
        }
        b.enqueue(ScanMessage::MerkleBlock(merkleblock(
            &blocks[h as usize],
            &[],
        )));
    }
    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b)],
        watch_set(),
        PART_KEY,
        StdRng::seed_from_u64(1),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
    )
    .unwrap();

    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();

    let (got_tx, got_id) = sink
        .0
        .iter()
        .find_map(|e| match e {
            ScanEvent::Tx { tx, txid, .. } => Some((tx.clone(), *txid)),
            _ => None,
        })
        .expect("the matched tx is delivered");
    assert_eq!(got_tx, tx);
    assert_eq!(got_id, got_tx.txid());
}

/// P6-X168-R C1: pass 2 replaces the watch's outpoints with every receive
/// pass 1 delivered, including a coin the watch already had and keyed.
/// That coin stays keyed, so neither pass 2 nor the hardening passes load
/// its outpoint; the coin first minted in this session is loaded. Before
/// the fix pass 2 cleared `keyed`, and a big wallet's later passes hit the
/// BIP37 cap again.
#[test]
fn x168_pass_2_keeps_a_keyed_redelivered_coin_out_of_its_filters() {
    let pay = |nlocktime: u32| RawTx {
        version: 3,
        tx_type: 0,
        inputs: Vec::new(),
        outputs: vec![TxOut {
            value: 1_000_000_000,
            script: p2pkh_script(&[1u8; 20]),
        }],
        nlocktime,
        extra_payload: Vec::new(),
    };
    // The watched, keyed coin (paid at h=1, re-delivered by pass 1) and a
    // new receive at h=3 whose spend at h=4 arms pass 2.
    let old = pay(101);
    let funding = pay(111);
    let spend = RawTx {
        version: 3,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: funding.txid(),
                vout: 0,
            },
            script_sig: Vec::new(),
            sequence: 0xffff_ffff,
        }],
        outputs: vec![TxOut {
            value: 990_000_000,
            script: p2pkh_script(&[9u8; 20]),
        }],
        nlocktime: 222,
        extra_payload: Vec::new(),
    };
    let keyed_coin = OutPoint {
        txid: old.txid(),
        vout: 0,
    };
    let new_coin = OutPoint {
        txid: funding.txid(),
        vout: 0,
    };
    let mut extras: Vec<Vec<RawTx>> = vec![Vec::new(); 8];
    extras[1].push(old.clone());
    extras[3].push(funding.clone());
    extras[4].push(spend.clone());
    let header_blocks = chain_with_extras(8, &extras);
    let (a, alog) = FilterPeer::new(chain_with_extras(8, &extras));
    let (b, blog) = FilterPeer::new(chain_with_extras(8, &extras));
    let watch = WatchSet {
        hash160s: vec![Hash160::from_stored([1u8; 20])],
        outpoints: vec![keyed_coin],
        keyed: [keyed_coin].into_iter().collect(),
        pubkeys: Vec::new(),
    };
    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&header_blocks),
        vec![Box::new(a), Box::new(b)],
        watch,
        PART_KEY,
        StdRng::seed_from_u64(7),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
    )
    .unwrap();
    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();
    assert!(
        sink.0
            .iter()
            .any(|ev| matches!(ev, ScanEvent::Tx { tx, .. } if tx.txid() == spend.txid())),
        "pass 2 still finds the spend"
    );

    let wire = |o: &OutPoint| {
        let mut e = Encoder::new();
        o.encode(&mut e).unwrap();
        e.finish()
    };
    let (k, n) = (wire(&keyed_coin), wire(&new_coin));
    let mut later: Vec<BloomFilter> = Vec::new();
    for log in [&alog, &blog] {
        let g = log.lock().unwrap();
        assert!(g.filters.len() >= 2, "pass 1 + pass 2 at least");
        for bytes in &g.filters {
            let f = BloomFilter::from_bytes(bytes).unwrap();
            assert!(!f.contains(&k), "no load holds the keyed coin's outpoint");
        }
        later.extend(
            g.filters[1..2]
                .iter()
                .map(|b| BloomFilter::from_bytes(b).unwrap()),
        );
    }
    assert!(
        later.iter().any(|f| f.contains(&n)),
        "pass 2 loads the coin first minted in this session"
    );
}
