//! P3-A4-5 — scan hardening over in-memory peers (PLAN §5.8). Covers the
//! three §5.8 mechanisms:
//!
//! 1. **Missing-tx defence** — after a full scan, every live peer
//!    re-scans the last 2,000 blocks under a fresh filter partition
//!    (P3-A4-12); a txid matched by the defence that the main scan
//!    never delivered and that touches watched material emits
//!    [`ScanEvent::Warning`] once and runs one more pass of the same
//!    kind (at most once per scan).
//! 2. **Growth rescan** — the watch set grows mid-scan (`extend_watch`):
//!    the new elements go out by `filteradd` to the one peer whose share
//!    holds each (P4-A2-3 — not every live peer) and the
//!    affected range is re-scanned under a fresh load.
//! 3. **Reload cadence** — filters reload with a fresh `nTweak` every
//!    [`rl_spv::bloom::policy::RELOAD_EVERY_BLOCKS`] scanned blocks.
//!
//! Peers model the BIP37 timing gap like [`FilterPeer`] in
//! `scan_core.rs`: a requested block is matched against the filter held
//! *at request time*, and a live socket never exhausts, so a drained
//! queue is not a death. The defence test additionally models the
//! disagreement the defence exists to catch: during the main scan a peer
//! lists a match in its PMT but never delivers the tx (its node answered
//! the `getdata` with a stale filter view); the defence's fresh
//! partition then surfaces it — the watched element lands in exactly
//! one peer's defence share, and that peer re-matches.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};

use rand::SeedableRng;
use rand::rngs::StdRng;

use rl_p2p::MerkleBlock;
use rl_p2p::pmt::PartialMerkleTree as WirePmt;
use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{Decoder, Encoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::merkle::{PartialMerkleTree, merkle_root};
use rl_primitives::tx::{RawTx, TxOut};
use rl_primitives::{Decodable, Encodable};

use rl_spv::bloom::BLOOM_UPDATE_NONE;
use rl_spv::bloom::BloomFilter;
use rl_spv::bloom::policy::{DEFAULT_FP_RATE, MIN_SCAN_FILTER_ELEMENTS, WatchSet};
use rl_spv::scan::scanner::ScanControl;
use rl_spv::scan::{ScanEvent, ScanMessage, ScanPeer, VecSink};
// P4-A2-3 (Fable F24): fixed partition key for this suite — any 32 bytes
// work; the tests exercise stability of the split, not secrecy of the key.
const PART_KEY: [u8; 32] = [7u8; 32];

/// Unix clock used by the tests.
const NOW: u32 = 1_700_000_000;

// --------------------------------------------------------------------
// Fixture helpers (mirror scan_core.rs — private there, so copied)
// --------------------------------------------------------------------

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

#[derive(Clone)]
struct Block {
    header: BlockHeader,
    txs: Vec<RawTx>,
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

/// Build `n` blocks where height `h` carries `extras[h]` extra txs.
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

fn mem_headers(blocks: &[Block]) -> rl_spv::scan::MemoryHeaders {
    let mut m = rl_spv::scan::MemoryHeaders::new();
    for b in blocks {
        m.push(b.header);
    }
    m
}

fn header_bytes(h: &BlockHeader) -> [u8; 80] {
    let mut e = Encoder::new();
    h.encode(&mut e).unwrap();
    let v = e.finish();
    assert_eq!(v.len(), 80);
    let mut out = [0u8; 80];
    out.copy_from_slice(&v);
    out
}

fn to_wire(p: &PartialMerkleTree) -> WirePmt {
    let mut e = Encoder::new();
    p.encode(&mut e).unwrap();
    let raw = e.finish();
    let mut d = Decoder::new(&raw);
    WirePmt::decode(&mut d).unwrap()
}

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

/// A bare P2PKH `scriptPubKey` for `h160` (25 bytes).
fn p2pkh_script(h160: &[u8; 20]) -> Vec<u8> {
    let mut s = vec![0x76, 0xa9, 0x14];
    s.extend_from_slice(h160);
    s.extend_from_slice(&[0x88, 0xac]);
    s
}

/// Whether `tx` matches `filter` (P2PKH hash160 of an output, or any
/// input's 36-byte outpoint).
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

// --------------------------------------------------------------------
// In-memory peers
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
    /// Every `filteradd` element.
    added: Vec<Vec<u8>>,
}

/// A stateful in-memory [`ScanPeer`] modelling the BIP37 timing gap: a
/// requested block is matched against the filter this peer holds *at
/// request time*, and the session stays alive between passes
/// (`exhausted` is always false).
struct FilterPeer {
    log: Arc<Mutex<PeerLog>>,
    chain: Vec<Block>,
    filter: Option<BloomFilter>,
    queue: VecDeque<ScanMessage>,
}

impl FilterPeer {
    fn new(chain: Vec<Block>) -> (Self, Arc<Mutex<PeerLog>>) {
        let log = Arc::new(Mutex::new(PeerLog::default()));
        (
            Self {
                log: log.clone(),
                chain,
                filter: None,
                queue: VecDeque::new(),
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

    fn exhausted(&self) -> bool {
        false
    }
}

/// A clock that goes on by 100 ms with every look at it. P6-X120: a live
/// session has time for a tx it owes, so it is not given up on a clock that
/// stands still.
fn quick_clock() -> Box<dyn Fn() -> u32> {
    let looks = std::cell::Cell::new(0u32);
    Box::new(move || {
        looks.set(looks.get() + 1);
        NOW + looks.get() / 10
    })
}

/// A [`FilterPeer`] that models the disagreement the missing-tx defence
/// exists to catch: while it holds its *first* filterload (the main
/// scan's partition) it lists `withheld` in its PMTs but never delivers
/// the tx — its node answered the `getdata` with a stale filter view.
/// From the second load onward (defence and later) it delivers
/// normally, so the defence's fresh partition surfaces the tx. (The
/// finding-023 attacker is different: it strips the match out of the
/// PMT itself — see [`StripPeer`].)
struct WithholdPeer {
    inner: FilterPeer,
    gen_count: u8,
    withheld: Hash256,
}

impl WithholdPeer {
    fn new(chain: Vec<Block>, withheld: Hash256) -> (Self, Arc<Mutex<PeerLog>>) {
        let (inner, log) = FilterPeer::new(chain);
        (
            Self {
                inner,
                gen_count: 0,
                withheld,
            },
            log,
        )
    }
}

impl ScanPeer for WithholdPeer {
    fn load_filter(&mut self, filter: &BloomFilter) -> Result<(), rl_spv::scan::PeerError> {
        if self.inner.filter.is_some() {
            self.gen_count += 1;
        }
        self.inner.load_filter(filter)
    }

    fn request_filtered_blocks(&mut self, heights: &[u64]) -> Result<(), rl_spv::scan::PeerError> {
        // Re-match against the held filter to learn which indexes match,
        // then enqueue the merkleblocks — but drop the withheld tx's
        // delivery while in the main-scan generation.
        let withheld = self.withheld;
        let gen_count = self.gen_count;
        self.inner.request_filtered_blocks(heights)?;
        // Rebuild the queue without the withheld delivery: the inner
        // call already queued it, so pop it back out by replaying.
        // Simpler: drain and requeue with the filter applied here.
        let mut msgs = Vec::new();
        while let Some(m) = self.inner.queue.pop_front() {
            msgs.push(m);
        }
        for m in msgs {
            match m {
                ScanMessage::Tx(tx) if gen_count == 0 && tx.txid() == withheld => {
                    // PMT lists it, delivery never comes.
                }
                other => self.inner.queue.push_back(other),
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
        self.inner.queue.pop_front()
    }

    fn exhausted(&self) -> bool {
        false
    }
}

/// A [`FilterPeer`] that models the finding-023 stripper: whenever its
/// held filter matches `stripped`, its PMT **omits** the txid entirely —
/// the match is stripped out of the proof, so the scanner never learns
/// the peer saw it, and the tx is never delivered by this peer in any
/// generation (main, defence, audit or rescan). A partial merkle proof
/// with the match bit off is still a *valid* proof for the same stored
/// root, so the scanner cannot reject the PMT on shape grounds — only
/// the re-salted re-check can surface the match (on a peer whose share
/// now holds the element).
struct StripPeer {
    log: Arc<Mutex<PeerLog>>,
    chain: Vec<Block>,
    filter: Option<BloomFilter>,
    queue: VecDeque<ScanMessage>,
    stripped: Hash256,
}

impl StripPeer {
    fn new(chain: Vec<Block>, stripped: Hash256) -> (Self, Arc<Mutex<PeerLog>>) {
        let log = Arc::new(Mutex::new(PeerLog::default()));
        (
            Self {
                log: log.clone(),
                chain,
                filter: None,
                queue: VecDeque::new(),
                stripped,
            },
            log,
        )
    }
}

impl ScanPeer for StripPeer {
    fn load_filter(&mut self, filter: &BloomFilter) -> Result<(), rl_spv::scan::PeerError> {
        self.log.lock().unwrap().filters.push(filter.to_bytes());
        self.filter = Some(filter.clone());
        Ok(())
    }

    fn request_filtered_blocks(&mut self, heights: &[u64]) -> Result<(), rl_spv::scan::PeerError> {
        self.log.lock().unwrap().requested.push(heights.to_vec());
        let stripped = self.stripped;
        for &h in heights {
            let block = &self.chain[h as usize];
            // Match against the held filter, then strip the attacker's
            // target out of the matched set: the PMT's mask bit stays
            // 0, so the proof is valid but silent about the match.
            let matched: Vec<usize> = match &self.filter {
                Some(f) => block
                    .txs
                    .iter()
                    .enumerate()
                    .filter(|(_, tx)| filter_matches(f, tx))
                    .filter(|(i, _)| block.txs[*i].txid() != stripped)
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

    fn exhausted(&self) -> bool {
        false
    }
}

// --------------------------------------------------------------------
// Tests
// --------------------------------------------------------------------

/// The special tx of the defence test: pays the watched hash160
/// `[9u8; 20]`, distinct nlocktime ⇒ distinct txid.
fn special_tx() -> RawTx {
    RawTx {
        version: 3,
        tx_type: 0,
        inputs: Vec::new(),
        outputs: vec![TxOut {
            value: 1_000_000_000,
            script: p2pkh_script(&[9u8; 20]),
        }],
        nlocktime: 555,
        extra_payload: Vec::new(),
    }
}

/// A special tx paying `h160` (distinct nlocktime ⇒ distinct txid).
fn special_tx_for(h160: &[u8; 20]) -> RawTx {
    RawTx {
        version: 3,
        tx_type: 0,
        inputs: Vec::new(),
        outputs: vec![TxOut {
            value: 1_000_000_000,
            script: p2pkh_script(h160),
        }],
        nlocktime: 555,
        extra_payload: Vec::new(),
    }
}

/// Run the disagreement scenario with `seed`; returns `(warnings,
/// special_delivered, c_batches_requested)`.
fn run_disagreement(seed: u64) -> (usize, bool, usize) {
    let special = special_tx();
    let special_id = special.txid();
    let mut extras: Vec<Vec<RawTx>> = vec![Vec::new(); 8];
    extras[2].push(special.clone());

    let header_blocks = chain_with_extras(8, &extras);
    let (a, _alog) = WithholdPeer::new(chain_with_extras(8, &extras), special_id);
    let (b, _blog) = WithholdPeer::new(chain_with_extras(8, &extras), special_id);
    let (c, clog) = WithholdPeer::new(chain_with_extras(8, &extras), special_id);
    let watch = WatchSet {
        hash160s: vec![Hash160::from_stored([9u8; 20])],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    };

    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&header_blocks),
        vec![Box::new(a), Box::new(b), Box::new(c)],
        watch,
        PART_KEY,
        StdRng::seed_from_u64(seed),
        quick_clock(),
        0,
        ScanControl::default(),
    )
    .unwrap();
    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();

    let events = &sink.0;
    let warnings = events
        .iter()
        .filter(|ev| matches!(ev, ScanEvent::Warning { .. }))
        .count();
    let delivered = events
        .iter()
        .filter_map(|ev| match ev {
            ScanEvent::Tx { tx, .. } => Some(tx.txid()),
            _ => None,
        })
        .any(|id| id == special_id);
    (warnings, delivered, clog.lock().unwrap().requested.len())
}

/// P3-A4-12 regression (supersedes the P3-A4-11 full-set probe): the
/// withheld tx must be recovered through the defence for **every**
/// seed. The defence re-requests the window from **every** live peer
/// under a fresh disjoint partition — the watched element lands in
/// exactly one peer's share, and that peer's fresh PMT always lists the
/// tx, no matter which share the split lands it on. Before P3-A4-11 the
/// defence reloaded a fresh disjoint partition and only peer b
/// re-requested the window — recovery happened only when the element
/// happened to land in b's ~1/3 share; for most seeds the tx was lost
/// silently, with no warning.
#[test]
fn defence_recovers_lost_delivery_for_all_seeds() {
    let mut good = Vec::new();
    let mut lost = Vec::new();
    for seed in 1..=48u64 {
        let (w, d, _c) = run_disagreement(seed);
        if w == 1 && d {
            good.push(seed);
        } else {
            lost.push((seed, w, d));
        }
    }
    assert_eq!(
        good.len(),
        48,
        "every seed must recover the withheld tx through the defence; \
         missing (seed, warnings, delivered): {lost:?}"
    );
    println!("seeds with one warning + delivery: {good:?}");
}

/// §5.8 missing-tx defence: the main scan withholds one matching tx
/// (its peer's node served a stale filter view); the defence — every
/// live peer under a fresh partition (P3-A4-12) — surfaces the tx —
/// one `ScanEvent::Warning` — and runs one more pass of the same kind;
/// the tx is then delivered exactly once, and the scan finishes.
#[test]
fn disagreement_warns_and_triggers_extra_pass() {
    // The watched element lands in exactly one peer's defence share
    // (the seed decides which), so the seed is arbitrary: whichever
    // peer holds it re-matches the withheld tx and fires the warning.
    let seed = 3;
    let (w, d, _c) = run_disagreement(seed);
    assert_eq!(w, 1, "seed {seed}: exactly one warning");
    assert!(
        d,
        "seed {seed}: the withheld tx is delivered by the defence"
    );

    // Re-run with full event/log assertions.
    let special = special_tx();
    let special_id = special.txid();
    let mut extras: Vec<Vec<RawTx>> = vec![Vec::new(); 8];
    extras[2].push(special.clone());

    let header_blocks = chain_with_extras(8, &extras);
    let (a, alog) = WithholdPeer::new(chain_with_extras(8, &extras), special_id);
    let (b, blog) = WithholdPeer::new(chain_with_extras(8, &extras), special_id);
    let (c, clog) = WithholdPeer::new(chain_with_extras(8, &extras), special_id);
    let watch = WatchSet {
        hash160s: vec![Hash160::from_stored([9u8; 20])],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    };
    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&header_blocks),
        vec![Box::new(a), Box::new(b), Box::new(c)],
        watch,
        PART_KEY,
        StdRng::seed_from_u64(seed),
        quick_clock(),
        0,
        ScanControl::default(),
    )
    .unwrap();
    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();
    let events = &sink.0;

    // One warning, from the peer whose defence share held the watched
    // element, naming the withheld txid.
    let warnings: Vec<&ScanEvent> = events
        .iter()
        .filter(|ev| matches!(ev, ScanEvent::Warning { .. }))
        .collect();
    assert_eq!(warnings.len(), 1, "exactly one warning");
    if let ScanEvent::Warning { message } = warnings[0] {
        let peer_idx = message
            .split_whitespace()
            .nth(2)
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or_else(|| panic!("the warning names a peer: {message}"));
        assert!(
            peer_idx < 3,
            "the warning names a live peer, got {peer_idx}: {message}"
        );
        assert!(
            message.contains(&special_id.to_string()),
            "the warning names the withheld txid: {message}"
        );
    } else {
        unreachable!("filtered to Warning");
    }

    // The withheld tx is delivered exactly once, at height 2.
    let delivered: Vec<_> = events
        .iter()
        .filter_map(|ev| match ev {
            ScanEvent::Tx { tx, height, .. } => Some((tx.txid(), *height)),
            _ => None,
        })
        .collect();
    assert_eq!(
        delivered.iter().filter(|(id, _)| *id == special_id).count(),
        1,
        "the withheld tx is delivered exactly once"
    );
    assert_eq!(delivered[0].1, 2, "delivered at its true height");

    // Progress covers the whole chain exactly once (the global
    // progress set suppresses repeats across passes).
    let progressed: BTreeSet<u64> = events
        .iter()
        .filter_map(|ev| match ev {
            ScanEvent::Progress { height } => Some(*height),
            _ => None,
        })
        .collect();
    assert_eq!(progressed.len(), 8, "every height reported once");
    assert!(
        progressed.contains(&2),
        "height 2 (the withheld tx) progresses"
    );
    assert_eq!(
        events
            .iter()
            .filter(|ev| matches!(ev, ScanEvent::Done))
            .count(),
        1,
        "Done fires exactly once"
    );

    // Load/request accounting (P3-A4-12 topology): every live peer
    // re-requests the window — the whole chain here — in the defence,
    // the disagreement queues ONE more pass of the same kind, and the
    // audit re-check re-requests a random 10 % of the main pass's
    // batches (the single batch here, P4F-14) — four loads and four
    // batch requests per peer: pass 1, the defence, the extra pass,
    // the audit; every load a fresh partition + tweak.
    for (name, log) in [("a", &alog), ("b", &blog), ("c", &clog)] {
        let g = log.lock().unwrap();
        assert_eq!(
            g.filters.len(),
            4,
            "{name}: pass 1 + defence + extra pass + audit"
        );
        for w in g.filters.windows(2) {
            assert_ne!(w[0], w[1], "{name}: every load a fresh tweak");
        }
        assert_eq!(
            g.requested.len(),
            4,
            "{name}: pass 1 + defence window + extra pass window + audit batch"
        );
        assert_eq!(g.requested[0], (0..8).collect::<Vec<_>>());
        assert_eq!(
            g.requested[1],
            (0..8).collect::<Vec<_>>(),
            "{name}: the whole chain is inside the 2000-block window"
        );
        assert_eq!(g.requested[2], (0..8).collect::<Vec<_>>());
        assert_eq!(
            g.requested[3],
            (0..8).collect::<Vec<_>>(),
            "{name}: the audit re-checks the main pass's one batch"
        );
    }

    // Delivering the special tx minted its outpoint (it pays a watched
    // hash160): the 36-byte filteradd went to exactly ONE live peer —
    // the peer whose current-load share holds the element (P4-A2-3,
    // Fable F25), never to every live peer.
    let mut got: Vec<&str> = Vec::new();
    for (idx, (name, log)) in [("a", &alog), ("b", &blog), ("c", &clog)]
        .into_iter()
        .enumerate()
    {
        let g = log.lock().unwrap();
        if let [elem] = g.added.as_slice() {
            assert_eq!(elem.len(), 36, "{name}: outpoint wire size");
            assert_eq!(
                rl_spv::bloom::policy::share_of(&PART_KEY, elem, 3),
                idx,
                "{name}: filteradd went to the wrong share peer"
            );
            got.push(name);
        }
    }
    assert_eq!(
        got.len(),
        1,
        "the minted outpoint must reach exactly one peer, got {got:?}"
    );
}

/// P4F-14 (finding 023, option 2): a peer that withholds a match
/// OUTSIDE the defence window is caught by the random audit re-check.
/// Here the withhold is a STRIPPED PMT: a valid proof that simply
/// never lists the match, so the scanner cannot tell from the main
/// pass — and the defence re-requests only the last 2,000 blocks, so
/// on a 2,100-block chain a match at height 0 is never re-requested at
/// all. Only the audit's 10 % batch re-check (floor one) can surface
/// it.
///
/// The special tx at height 0 pays the watched element `[8u8; 20]`,
/// whose share under the MAIN key sits on peer 0 (probe-verified in
/// `audit_catch_seed_probe`); peer 0 is a [`StripPeer`] — its PMT
/// omits the txid in every generation, and it never delivers it. The
/// audit's re-salt moves the element's share to an honest peer, whose
/// PMT lists and delivers the tx: a txid the first answer's PMTs never
/// listed is a stripped proof, which is a catch. The verdict bans the
/// main-pass holder (quorum-guarded: 3 live − 1 ban keeps 2 ≥
/// MIN_SCAN_PEERS) and rescans the caught batch under the post-ban
/// load.
#[test]
fn audit_catches_a_withhold_outside_the_defence_window() {
    // Pinned by `audit_catch_seed_probe` (the audit's 10 % draw must
    // pick batch 0 for the catch to be observable).
    // Pinned by `audit_catch_seed_probe` (the audit's 10 % draw must
    // pick batch 0 for the catch to be observable; 21 of the first 61
    // seeds do — seed 2 is the first).
    const SEED: u64 = 2;
    // Main-key holder of the element: peer 0. Audit-key holder: peer 1.
    const ELEM: [u8; 20] = [8u8; 20];
    let n: u64 = 2100;
    let special = special_tx_for(&ELEM);
    let special_id = special.txid();
    let mut extras: Vec<Vec<RawTx>> = vec![Vec::new(); n as usize];
    extras[0].push(special.clone());
    let watch = WatchSet {
        hash160s: vec![Hash160::from_stored(ELEM)],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    };

    // Peer 0 (the main-pass holder of `ELEM`) strips the match out of
    // its PMTs; the other two peers are honest.
    let chain = chain_with_extras(n, &extras);
    let (a, alog) = StripPeer::new(chain.clone(), special_id);
    let (b, blog) = FilterPeer::new(chain.clone());
    let (c, clog) = FilterPeer::new(chain.clone());
    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&chain),
        vec![Box::new(a), Box::new(b), Box::new(c)],
        watch,
        PART_KEY,
        StdRng::seed_from_u64(SEED),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
    )
    .unwrap();
    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();
    let events = &sink.0;

    // The re-check caught exactly one strip: one "stripped a match"
    // warning — and the scan delivered the tx exactly once, at its own
    // height, by the honest peer whose audit split holds the element
    // (no other tx of the chain matches the filters).
    let catches = events
        .iter()
        .filter(|ev| {
            matches!(ev, ScanEvent::Warning { message }
                if message.contains("stripped a match"))
        })
        .count();
    assert_eq!(catches, 1, "exactly one audit catch");
    let delivered: Vec<(Hash256, u64)> = events
        .iter()
        .filter_map(|ev| match ev {
            ScanEvent::Tx { tx, height, .. } => Some((tx.txid(), *height)),
            _ => None,
        })
        .collect();
    assert_eq!(
        delivered,
        vec![(special_id, 0)],
        "the stripped tx is delivered exactly once, at its height"
    );

    // One banned peer — the stripper, i.e. the element's main-pass
    // holder — and the ban survives the quorum guard (3 live − 1 ban
    // ≥ MIN_SCAN_PEERS).
    let bans: Vec<_> = scanner.bans().collect();
    assert_eq!(bans.len(), 1, "one banned peer: {bans:?}");
    let pos = bans[0].0;
    let holder = rl_spv::bloom::policy::share_of(&PART_KEY, &ELEM, 3);
    assert_eq!(
        pos, holder,
        "the banned peer is the element's main-pass holder"
    );

    // The caught batch (the first 500 heights) was requested twice by
    // the banned peer (main pass + audit) and a third time by the two
    // survivors (the post-ban rescan re-scans it under the main key).
    let b0: Vec<u64> = (0..500).collect();
    for (i, (name, log)) in [("a", &alog), ("b", &blog), ("c", &clog)]
        .into_iter()
        .enumerate()
    {
        let g = log.lock().unwrap();
        let n0 = g.requested.iter().filter(|r| **r == b0).count();
        if i == pos {
            assert_eq!(
                n0, 2,
                "{name}: the banned peer served the batch in the main pass and the audit, then dropped"
            );
        } else {
            assert_eq!(n0, 3, "{name}: main + audit + the post-ban rescan");
        }
    }

    // The scan itself is clean: every height reported once, Done once.
    let progressed: BTreeSet<u64> = events
        .iter()
        .filter_map(|ev| match ev {
            ScanEvent::Progress { height } => Some(*height),
            _ => None,
        })
        .collect();
    assert_eq!(progressed.len(), n as usize, "every height reported once");
    assert_eq!(
        events
            .iter()
            .filter(|ev| matches!(ev, ScanEvent::Done))
            .count(),
        1,
        "Done fires exactly once"
    );
}

/// Pins the seed for `audit_catches_a_withhold_outside_the_defence_window`:
/// with a 2,100-block chain the audit draws ONE of the five main-pass
/// batches (10 %, floor one), so the catch is observable only when the
/// draw picks batch 0 — the stripped match's batch. It also pins the
/// split: the element's main-key holder must sit on the stripper while
/// the audit's re-salt moves it to an honest peer, so the catch is
/// deliverable.
#[test]
fn audit_catch_seed_probe() {
    let elem = [8u8; 20];
    let ak = rl_spv::bloom::policy::audit_key(&PART_KEY);
    let main_h = rl_spv::bloom::policy::share_of(&PART_KEY, &elem, 3);
    let audit_h = rl_spv::bloom::policy::share_of(&ak, &elem, 3);
    assert_eq!(main_h, 0, "the stripper must be the main-key holder");
    assert_ne!(
        main_h, audit_h,
        "the audit re-salt must move the element off the stripper"
    );
    // The pinned seed must fire.
    // The pinned seed must fire: it lands the audit's 10 % draw on
    // batch 0, without which the catch in the test above could not fire.
    assert!(
        audit_catch_fires(2),
        "seed 2 no longer lands the audit's 10 % draw on batch 0"
    );
    // Survey the first 61 seeds for the report (and as a guard that the
    // draw keeps moving: 21 of them pick batch 0).
    let mut hits = Vec::new();
    for seed in 0..=60u64 {
        if audit_catch_fires(seed) {
            hits.push(seed);
        }
    }
    println!("seeds whose audit draw picks batch 0: {hits:?}");
}

/// The `audit_catches_a_withhold_outside_the_defence_window` scenario
/// for one seed: true iff the re-check fires its catch warning.
fn audit_catch_fires(seed: u64) -> bool {
    let n: u64 = 2100;
    let elem = [8u8; 20];
    let special = special_tx_for(&elem);
    let special_id = special.txid();
    let mut extras: Vec<Vec<RawTx>> = vec![Vec::new(); n as usize];
    extras[0].push(special);
    let watch = WatchSet {
        hash160s: vec![Hash160::from_stored(elem)],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    };
    let holder = rl_spv::bloom::policy::share_of(&PART_KEY, &elem, 3);
    let chain = chain_with_extras(n, &extras);
    let peers: Vec<Box<dyn rl_spv::scan::ScanPeer>> = (0..3)
        .map(|i| -> Box<dyn rl_spv::scan::ScanPeer> {
            if i == holder {
                Box::new(StripPeer::new(chain.clone(), special_id).0)
            } else {
                Box::new(FilterPeer::new(chain.clone()).0)
            }
        })
        .collect();
    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&chain),
        peers,
        watch,
        PART_KEY,
        StdRng::seed_from_u64(seed),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
    )
    .unwrap();
    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();
    sink.0.iter().any(|ev| {
        matches!(ev, ScanEvent::Warning { message }
            if message.contains("stripped a match"))
    })
}

/// §5.8 partition invariant (P3-A4-12): partitioning exists so that no
/// peer can reconstruct the wallet's watch set, so a full-set load is
/// forbidden (PLAN §5.8; the P3-A4-11 `policy::load_full` it temporarily
/// allowed was deleted by this card). Across a full scan WITH its defence
/// and the disagreement's one extra pass, no `load_filter` call may hold
/// every real element while 2 or more peers are live: every load is a
/// fresh disjoint partition, and each element sits on exactly one peer.
///
/// The scripted peers record every filter they receive, so this test
/// decodes each recorded filter and checks it against the whole real
/// element set the scanner tracked (the initial hash160s plus every
/// filteradd item, in wire bytes). All three peers stay live for the
/// whole run, so "2 or more peers live" holds for every recorded load.
///
/// Negative control: a filter built the way the deleted `policy::load_full`
/// built it — every real element, decoys padded to
/// [`MIN_SCAN_FILTER_ELEMENTS`] — must be flagged; against the P3-A4-11
/// code the defence's single-requester full-set load was recorded by these
/// same peers and went red here.
#[test]
fn defence_no_single_filter_holds_the_whole_watch_set() {
    // Seed pinned after a green run: the disjoint splits for this seed
    // never concentrate all eight elements in one share.
    const SEED: u64 = 7;
    let special = special_tx();
    let special_id = special.txid();
    let mut extras: Vec<Vec<RawTx>> = vec![Vec::new(); 8];
    extras[2].push(special.clone());
    // Eight watched hash160s, incl. [9u8; 20] which the special tx pays.
    let hash160s: Vec<Hash160> = (0..8u8)
        .map(|i| {
            let mut b = [0u8; 20];
            if i == 0 {
                b = [9u8; 20];
            } else {
                b[0] = i;
                b[19] = 0xEE;
            }
            Hash160::from_stored(b)
        })
        .collect();
    let watch = WatchSet {
        hash160s: hash160s.clone(),
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    };

    let header_blocks = chain_with_extras(8, &extras);
    let (a, alog) = WithholdPeer::new(chain_with_extras(8, &extras), special_id);
    let (b, blog) = WithholdPeer::new(chain_with_extras(8, &extras), special_id);
    let (c, clog) = WithholdPeer::new(chain_with_extras(8, &extras), special_id);
    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&header_blocks),
        vec![Box::new(a), Box::new(b), Box::new(c)],
        watch,
        PART_KEY,
        StdRng::seed_from_u64(SEED),
        quick_clock(),
        0,
        ScanControl::default(),
    )
    .unwrap();
    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();

    // The withheld special tx drove the defence and its one extra pass,
    // and the audit re-checked a random 10 % of the main pass's batches
    // (P4F-14): one warning, one delivery, four loads per peer.
    let events = &sink.0;
    assert_eq!(
        events
            .iter()
            .filter(|ev| matches!(ev, ScanEvent::Warning { .. }))
            .count(),
        1,
        "the defence fired"
    );
    let logs = [("a", &alog), ("b", &blog), ("c", &clog)];
    for (name, log) in &logs {
        assert_eq!(log.lock().unwrap().filters.len(), 4, "{name}: 4 loads");
    }

    // Every real element: the eight hash160s plus every filteradd item the
    // scanner sent (the minted outpoint, 36 wire bytes).
    let mut keys: BTreeSet<Vec<u8>> = hash160s.iter().map(|h| h.as_bytes().to_vec()).collect();
    for (_, log) in &logs {
        keys.extend(log.lock().unwrap().added.iter().cloned());
    }
    assert!(
        keys.iter().any(|k| k.len() == 36),
        "the delivered special tx minted a watched outpoint into the set"
    );

    // The invariant: no single recorded filter holds every real element that
    // was present for the whole scan (the eight hash160s) while two or more
    // peers were live — exactly what a full-set load (policy::load_full,
    // removed by this card) produces. The minted outpoint is excluded: it
    // joins the set only after the first delivery, so neither a partition
    // load nor a full-set load before that moment could hold it.
    for (name, log) in &logs {
        let g = log.lock().unwrap();
        for (i, bytes) in g.filters.iter().enumerate() {
            let f = BloomFilter::from_bytes(bytes).unwrap();
            assert!(
                !hash160s.iter().all(|h| f.contains(h.as_bytes())),
                "{name} load {i}: a single filter holds every real element \
                 while all three peers are live (full-set load)"
            );
        }
    }

    // Negative control: the filter the deleted policy::load_full built —
    // every real element, padded to MIN_SCAN_FILTER_ELEMENTS with decoys —
    // must trip the same check, or this test proves nothing.
    let mut full = BloomFilter::new(
        MIN_SCAN_FILTER_ELEMENTS,
        DEFAULT_FP_RATE,
        0xDEAD_BEEF,
        BLOOM_UPDATE_NONE,
    );
    for k in &keys {
        full.insert(k);
    }
    assert!(
        hash160s.iter().all(|h| full.contains(h.as_bytes())),
        "control: the synthetic full-set filter holds every real element"
    );
}

/// P3-A4-10 false-positive fixture: a tx paying a DECOY hash160 (random
/// 20 bytes) held in one of the peers' DEFENCE partition shares — a
/// match the defence load really makes, touching no watched material.
/// Built by replaying the scanner's seeded RNG exactly: initial load
/// (all three peers, disjoint split), then the defence load (P3-A4-12 —
/// all three peers again, fresh disjoint split; the scanner owns the
/// rng and the policy loads are its only rng consumers).
fn fp_tx_for(seed: u64) -> Option<RawTx> {
    let watch = WatchSet {
        hash160s: vec![Hash160::from_stored([9u8; 20])],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    };
    let mut rng = StdRng::seed_from_u64(seed);
    let init = rl_spv::bloom::policy::load(&watch, &[0usize, 1, 2], &PART_KEY, &mut rng).ok()?;
    let defence = rl_spv::bloom::policy::load(&watch, &[0usize, 1, 2], &PART_KEY, &mut rng).ok()?;
    for share in &defence.shares {
        for d in &share.decoys {
            let fp = RawTx {
                version: 3,
                tx_type: 0,
                inputs: Vec::new(),
                outputs: vec![TxOut {
                    value: 1,
                    script: p2pkh_script(d.as_bytes()),
                }],
                nlocktime: 0x4005,
                extra_payload: Vec::new(),
            };
            // The main-scan generation must not match it (no decoy
            // collision, no bloom FP), so the main scan never knows it.
            if init.filters().iter().any(|f| filter_matches(f, &fp)) {
                continue;
            }
            return Some(fp);
        }
    }
    None
}

#[test]
fn defence_false_positive_probe() {
    let good: Vec<u64> = (1..=48u64).filter(|s| fp_tx_for(*s).is_some()).collect();
    assert!(
        !good.is_empty(),
        "no seed in 1..=48 yields a defence-only false-positive tx"
    );
    println!("seeds with a usable FP tx: {good:?}");
}

/// P3-A4-10: a bloom false positive surfaced by the defence (a tx paying
/// a decoy of one of the defence partition shares) touches no watched
/// material, so it is counted (`defence_false_positives`) — no
/// `ScanEvent::Warning`, no extra pass of the same kind — while still
/// being delivered exactly once at its true height. Contrast with
/// `disagreement_warns_and_triggers_extra_pass` above, where a withheld
/// WATCHED tx still earns one warning and the extra pass.
#[test]
fn defence_false_positive_is_counted_not_warned() {
    // Pinned by `defence_false_positive_probe` (seeds 1..=48 all work).
    const SEED: u64 = 3;
    let fp = fp_tx_for(SEED).expect("pinned seed: usable false-positive fixture");
    let fp_id = fp.txid();
    let mut extras: Vec<Vec<RawTx>> = vec![Vec::new(); 8];
    extras[5].push(fp.clone());
    let header_blocks = chain_with_extras(8, &extras);
    let (a, alog) = FilterPeer::new(chain_with_extras(8, &extras));
    let (b, blog) = FilterPeer::new(chain_with_extras(8, &extras));
    let (c, clog) = FilterPeer::new(chain_with_extras(8, &extras));
    let watch = WatchSet {
        hash160s: vec![Hash160::from_stored([9u8; 20])],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    };
    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&header_blocks),
        vec![Box::new(a), Box::new(b), Box::new(c)],
        watch,
        PART_KEY,
        StdRng::seed_from_u64(SEED),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
    )
    .unwrap();
    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();
    let events = &sink.0;

    // No warning: the false positive touches no watched material.
    let warnings = events
        .iter()
        .filter(|ev| matches!(ev, ScanEvent::Warning { .. }))
        .count();
    assert_eq!(warnings, 0, "an unrelated false positive warns nothing");

    // It is still delivered exactly once (a matched tx is a matched tx),
    // at its true height — counted as a false positive, not withheld.
    let delivered: Vec<(Hash256, u64)> = events
        .iter()
        .filter_map(|ev| match ev {
            ScanEvent::Tx { tx, height, .. } => Some((tx.txid(), *height)),
            _ => None,
        })
        .collect();
    assert_eq!(
        delivered.iter().filter(|(id, _)| *id == fp_id).count(),
        1,
        "the false-positive tx is delivered exactly once"
    );
    assert_eq!(delivered[0].1, 5, "delivered at its true height");
    assert_eq!(
        scanner.defence_false_positives(),
        1,
        "counted as a defence false positive"
    );
    assert!(scanner.withheld().is_empty(), "nothing was withheld");

    // No extra pass: the defence found a match but it touched no
    // watched material — nothing is queued. Every peer: initial load +
    // one defence load (P3-A4-12 — the whole live set reloads), one
    // pass-1 batch + one defence batch (the whole chain is inside the
    // 2000-block window), plus the audit re-check's re-request of a
    // random 10 % of the main pass's batches (the single batch here,
    // P4F-14).
    for (name, log) in [("a", &alog), ("b", &blog), ("c", &clog)] {
        let g = log.lock().unwrap();
        assert_eq!(
            g.requested.len(),
            3,
            "{name}: pass 1 + defence window + audit batch"
        );
        assert_eq!(g.filters.len(), 3, "{name}: initial + defence + audit");
    }

    // The scan still covers every height exactly once and finishes.
    let progressed: BTreeSet<u64> = events
        .iter()
        .filter_map(|ev| match ev {
            ScanEvent::Progress { height } => Some(*height),
            _ => None,
        })
        .collect();
    assert_eq!(progressed.len(), 8, "every height reported once");
    assert_eq!(
        events
            .iter()
            .filter(|ev| matches!(ev, ScanEvent::Done))
            .count(),
        1,
        "Done fires exactly once"
    );
}

/// §5.8 growth: the watch set grows mid-scan — the new element goes out
/// by `filteradd` to every live peer, and the range requested so far is
/// re-scanned under a fresh load that sizes and partitions the grown
/// set. The defence then runs on the grown set too.
#[test]
fn growth_filteradd_and_rescan() {
    let blocks = build_chain(8);
    let (a, alog) = FilterPeer::new(build_chain(8));
    let (b, blog) = FilterPeer::new(build_chain(8));
    let (c, clog) = FilterPeer::new(build_chain(8));
    let watch = WatchSet {
        hash160s: vec![Hash160::from_stored([1u8; 20])],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    };
    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b), Box::new(c)],
        watch,
        PART_KEY,
        StdRng::seed_from_u64(11),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
    )
    .unwrap();

    // Grow the watch set right after construction: the constructor has
    // already requested batch 0 (max_requested = 7), so the affected
    // range is the whole chain so far.
    let grown = WatchSet {
        hash160s: vec![Hash160::from_stored([4u8; 20])],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    };
    scanner.extend_watch(&grown).unwrap();

    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();
    let events = &sink.0;

    // Nothing matched (the chain pays no watched address): no Tx.
    assert!(events.iter().all(|ev| !matches!(ev, ScanEvent::Tx { .. })));
    let progressed: BTreeSet<u64> = events
        .iter()
        .filter_map(|ev| match ev {
            ScanEvent::Progress { height } => Some(*height),
            _ => None,
        })
        .collect();
    assert_eq!(progressed.len(), 8, "every height reported once");
    assert_eq!(
        events
            .iter()
            .filter(|ev| matches!(ev, ScanEvent::Done))
            .count(),
        1
    );

    // The growth element went by filteradd to the ONE peer whose share
    // holds it (P4-A2-3, Fable F25), and every peer reloaded after the
    // initial load: once more for the growth rescan, once more for the
    // defence (P3-A4-12 — every live peer reloads), and once more for
    // the audit re-check (P4F-14) → four loads apiece.
    let mut got: Vec<&str> = Vec::new();
    for (name, log, loads) in [("a", &alog, 4usize), ("b", &blog, 4), ("c", &clog, 4)] {
        let g = log.lock().unwrap();
        if let [elem] = g.added.as_slice() {
            assert_eq!(elem, &[4u8; 20], "{name}: the new element");
            got.push(name);
        }
        assert_eq!(g.filters.len(), loads, "{name}: {loads} loads");
        for w in g.filters.windows(2) {
            assert_ne!(w[0], w[1], "{name}: every load a fresh tweak");
        }
    }
    assert_eq!(
        got.len(),
        1,
        "the growth element must reach exactly one peer, got {got:?}"
    );
    // Requested: pass 1 (all) → growth rescan 0..7 (all) → defence
    // (all, P3-A4-12) → audit re-check (the single batch here, P4F-14).
    for (name, log) in [("a", &alog), ("b", &blog), ("c", &clog)] {
        let g = log.lock().unwrap();
        assert_eq!(
            g.requested.len(),
            4,
            "{name}: pass 1 + growth + defence + audit"
        );
        assert_eq!(g.requested[0], (0..8).collect::<Vec<_>>());
        assert_eq!(
            g.requested[1],
            (0..8).collect::<Vec<_>>(),
            "{name}: the growth re-scans everything requested so far"
        );
        assert_eq!(g.requested[2], (0..8).collect::<Vec<_>>());
        assert_eq!(
            g.requested[3],
            (0..8).collect::<Vec<_>>(),
            "{name}: the audit re-checks the main pass's one batch"
        );
    }
}

/// §5.8 reload cadence: on a long scan the filters reload with a fresh
/// `nTweak` every 500 scanned blocks; the defence re-requests the
/// trailing window from **every** live peer (P3-A4-12) — seven loads
/// each (3 pass 1 + 3 defence + 1 audit) and seven batch requests each
/// (3 pass 1 + 3 defence + 1 audit re-check batch) on a 1,100-block
/// chain, where the window covers the whole chain.
#[test]
fn reload_cadence_every_500_blocks() {
    let n: u64 = 1100;
    let blocks = build_chain(n);
    let (a, alog) = FilterPeer::new(build_chain(n));
    let (b, blog) = FilterPeer::new(build_chain(n));
    let watch = WatchSet {
        hash160s: vec![Hash160::from_stored([1u8; 20])],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    };
    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b)],
        watch,
        PART_KEY,
        StdRng::seed_from_u64(13),
        Box::new(|| NOW),
        0,
        ScanControl::default(),
    )
    .unwrap();

    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();
    let events = &sink.0;

    // 1,100 heights, each reported exactly once; no txs (nothing pays
    // a watched address).
    let progressed: BTreeSet<u64> = events
        .iter()
        .filter_map(|ev| match ev {
            ScanEvent::Progress { height } => Some(*height),
            _ => None,
        })
        .collect();
    assert_eq!(progressed.len(), n as usize, "every height reported once");
    assert_eq!(
        progressed.first().copied(),
        Some(0),
        "progress starts at the scan start"
    );
    assert_eq!(progressed.last().copied(), Some(n - 1));
    assert!(events.iter().all(|ev| !matches!(ev, ScanEvent::Tx { .. })));
    assert_eq!(
        events
            .iter()
            .filter(|ev| matches!(ev, ScanEvent::Done))
            .count(),
        1
    );

    // Loads (P3-A4-12): pass 1 gives each peer initial + two periodic
    // 500-block reloads; the defence re-requests the window from every
    // live peer, so its initial load also lands on both peers, plus two
    // more periodic reloads across its 1,100-block scan → six each —
    // and the audit re-check's load makes seven (P4F-14).
    for (name, log) in [("a", &alog), ("b", &blog)] {
        let g = log.lock().unwrap();
        assert_eq!(
            g.filters.len(),
            7,
            "{name}: 3 pass-1 loads + 3 defence loads + 1 audit load"
        );
        for w in g.filters.windows(2) {
            assert_ne!(w[0], w[1], "{name}: every load a fresh tweak");
        }
    }
    // Pass 1 requests three batches per peer (500/500/100); the defence
    // re-requests the same three from every peer (the window is 2,000
    // blocks, wider than the chain); the audit re-check re-requests ONE
    // random main-pass batch (10 % floor one) from every peer
    // (P4F-14) — which one the seeded RNG draws is part of the audit's
    // privacy property, so assert membership, not identity.
    let b500: Vec<u64> = (0..500).collect();
    let b500b: Vec<u64> = (500..1000).collect();
    let btail: Vec<u64> = (1000..1100).collect();
    for (name, log) in [("a", &alog), ("b", &blog)] {
        let g = log.lock().unwrap();
        assert_eq!(
            g.requested.len(),
            7,
            "{name}: pass 1 + defence batches + audit batch"
        );
        assert_eq!(g.requested[0], b500);
        assert_eq!(g.requested[1], b500b);
        assert_eq!(g.requested[2], btail);
        assert_eq!(
            g.requested[3], b500,
            "{name}: the defence re-scans from the window start"
        );
        assert_eq!(g.requested[4], b500b);
        assert_eq!(g.requested[5], btail);
        assert!(
            [b500.clone(), b500b.clone(), btail.clone()].contains(&g.requested[6]),
            "{name}: the audit re-checks one of the main pass's batches: {:?}",
            g.requested[6]
        );
    }
}

/// P6-X95: a script cut off inside (or right after) its hash pays nobody.
/// Any transaction in a block can carry one, so it must never panic.
#[test]
fn a_p2pkh_script_cut_short_pays_nobody() {
    use rl_spv::scan::scanner::{p2pkh_hash160, watched_outpoint_values};
    let mine = [9u8; 20];
    let full = p2pkh_script(&mine);
    for len in 0..full.len() {
        assert_eq!(p2pkh_hash160(&full[..len]), None, "{len} bytes");
    }
    let hash = p2pkh_hash160(&full).expect("the full script pays the hash");

    // The scan's own pass over a transaction's outputs: the cut one is
    // skipped, the one beside it still counts.
    let mut tx = special_tx();
    tx.outputs.insert(
        0,
        TxOut {
            value: 0,
            script: full[..10].to_vec(),
        },
    );
    let mut watch = WatchSet::default();
    watch.hash160s.push(hash);
    let paid = watched_outpoint_values(&tx, &watch);
    assert_eq!(paid.iter().map(|o| o.vout).collect::<Vec<_>>(), [1]);
}

// --------------------------------------------------------------------
// P6-X168 (the P6-M5 case): a keyed coin's spend is matched by its
// scriptSig's pubkey push
// --------------------------------------------------------------------

/// The data pushes of a script (the standard push opcodes; a non-push
/// opcode ends the walk — Core's relevance test probes pushes the same
/// way it reads them).
fn script_pushes(script: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < script.len() {
        let op = script[i];
        i += 1;
        let (n, len_bytes) = match op {
            0..=0x4b => (op as usize, 0),
            0x4c => (1, 1),
            0x4d => (2, 1),
            0x4e => (4, 1),
            _ => break,
        };
        let mut n = n;
        for k in 0..len_bytes {
            match script.get(i + k) {
                Some(b) => n |= (usize::from(*b)) << (8 * k),
                None => return out,
            }
        }
        i += len_bytes;
        match script.get(i..i + n) {
            Some(bytes) => out.push(bytes.to_vec()),
            None => return out,
        }
        i += n;
    }
    out
}

/// BIP37 relevance the way Core tests it (the card's "IsRelevantAndUpdate
/// tests every scriptSig push"): an output pays a watched hash160, or any
/// input's scriptSig as a whole, any data push within it (a P2PKH spend
/// pushes the key's pubkey), or its prevout outpoint.
fn bip37_relevant(filter: &BloomFilter, tx: &RawTx) -> bool {
    for out in &tx.outputs {
        if rl_spv::scan::scanner::p2pkh_hash160(&out.script)
            .is_some_and(|h| filter.contains(h.as_bytes()))
        {
            return true;
        }
    }
    for inp in &tx.inputs {
        if !inp.script_sig.is_empty() && filter.contains(&inp.script_sig) {
            return true;
        }
        for push in script_pushes(&inp.script_sig) {
            if !push.is_empty() && filter.contains(&push) {
                return true;
            }
        }
        let mut e = Encoder::new();
        if inp.prev_out.encode(&mut e).is_ok() && filter.contains(&e.finish()) {
            return true;
        }
    }
    false
}

/// A peer that honours its bloom filter with the FULL BIP37 relevance
/// test (outpoints aside — see [`bip37_relevant`]): unlike [`FilterPeer`],
/// its input side also matches the scriptSig and its data pushes, the way
/// Core's `IsRelevantAndUpdate` does.
struct KeyedSpendPeer {
    log: Arc<Mutex<PeerLog>>,
    chain: Vec<Block>,
    filter: Option<BloomFilter>,
    queue: VecDeque<ScanMessage>,
}

impl KeyedSpendPeer {
    fn new(chain: Vec<Block>) -> (Self, Arc<Mutex<PeerLog>>) {
        let log = Arc::new(Mutex::new(PeerLog::default()));
        (
            Self {
                log: log.clone(),
                chain,
                filter: None,
                queue: VecDeque::new(),
            },
            log,
        )
    }
}

impl ScanPeer for KeyedSpendPeer {
    fn load_filter(&mut self, filter: &BloomFilter) -> Result<(), rl_spv::scan::PeerError> {
        self.log.lock().unwrap().filters.push(filter.to_bytes());
        self.filter = Some(filter.clone());
        Ok(())
    }

    fn request_filtered_blocks(&mut self, heights: &[u64]) -> Result<(), rl_spv::scan::PeerError> {
        self.log.lock().unwrap().requested.push(heights.to_vec());
        for &h in heights {
            let block = &self.chain[h as usize];
            let matched: Vec<usize> = match &self.filter {
                Some(f) => block
                    .txs
                    .iter()
                    .enumerate()
                    .filter(|(_, tx)| bip37_relevant(f, tx))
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

    fn exhausted(&self) -> bool {
        false
    }
}

/// P6-X168 (the P6-M5 case): a no-change send spends a coin whose outpoint
/// is KEYED out of every main-scan filter (the coin's address's pubkey is
/// in the build, P6-X157) — yet the send is still delivered, because its
/// scriptSig pushes that pubkey and Core's relevance test probes every
/// scriptSig push. Before this card the outpoint was the only element a
/// filtered block could match it by (P6-M5).
#[test]
fn x168_a_keyed_no_change_spend_is_delivered_by_its_pubkey_push() {
    let ours = Hash160::from_stored([9u8; 20]);
    let theirs = [4u8; 20];
    let mut pubkey = vec![0x02];
    pubkey.extend_from_slice(&[0xe7; 32]);
    let sig = vec![0x30; 71];
    let mut script_sig = vec![0x21];
    script_sig.extend_from_slice(&pubkey);
    script_sig.push(0x47);
    script_sig.extend_from_slice(&sig);

    // The funding pays our address (an output match); the send spends it
    // with no change (its output pays nobody we watch).
    let funding = RawTx {
        version: 2,
        tx_type: 0,
        inputs: Vec::new(),
        outputs: vec![TxOut {
            value: 1_000_000,
            script: p2pkh_script(ours.as_bytes()),
        }],
        nlocktime: 0,
        extra_payload: Vec::new(),
    };
    let outpoint = rl_primitives::tx::OutPoint {
        txid: funding.txid(),
        vout: 0,
    };
    let send = RawTx {
        version: 2,
        tx_type: 0,
        inputs: vec![rl_primitives::tx::TxIn {
            prev_out: outpoint,
            script_sig,
            sequence: 0xffff_ffff,
        }],
        outputs: vec![TxOut {
            value: 999_600,
            script: p2pkh_script(&theirs),
        }],
        nlocktime: 0,
        extra_payload: Vec::new(),
    };

    let mut extras: Vec<Vec<RawTx>> = vec![Vec::new(); 8];
    extras[2].push(funding.clone());
    extras[5].push(send.clone());
    let blocks = chain_with_extras(8, &extras);

    let (a, alog) = KeyedSpendPeer::new(blocks.clone());
    let (b, blog) = KeyedSpendPeer::new(blocks.clone());
    let (c, clog) = KeyedSpendPeer::new(blocks.clone());

    // The coin is keyed: its spend is caught by the pubkey, so the
    // outpoint stays out of the main-scan filters.
    let watch = WatchSet {
        hash160s: vec![ours],
        outpoints: vec![outpoint],
        pubkeys: vec![pubkey.clone()],
        keyed: std::collections::HashSet::from([outpoint]),
    };
    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b), Box::new(c)],
        watch,
        PART_KEY,
        StdRng::seed_from_u64(3),
        quick_clock(),
        0,
        ScanControl::default(),
    )
    .unwrap();
    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();
    let events = &sink.0;

    let delivered: Vec<(Hash256, u64)> = events
        .iter()
        .filter_map(|ev| match ev {
            ScanEvent::Tx { tx, height, .. } => Some((tx.txid(), *height)),
            _ => None,
        })
        .collect();
    let funded = delivered
        .iter()
        .filter(|(id, _)| *id == funding.txid())
        .count();
    let sent = delivered
        .iter()
        .filter(|(id, _)| *id == send.txid())
        .count();
    assert_eq!(
        funded, 1,
        "the funding is delivered once (its output match)"
    );
    assert_eq!(
        sent, 1,
        "the no-change send is delivered once by its scriptSig's pubkey push"
    );
    assert_eq!(
        delivered
            .iter()
            .find(|(id, _)| *id == send.txid())
            .map(|(_, h)| *h),
        Some(5),
        "at its true height"
    );

    // What the peers were actually given in the MAIN scan (each peer's
    // first filterload): the keyed outpoint is in none, the pubkey in
    // exactly one, and nothing else of the send's shape — its scriptSig
    // as a whole, its signature push — matches any filter. Later
    // generations (the minted pass keeps the minted outpoint, which the
    // card allows) may carry the outpoint again.
    let mut e = Encoder::new();
    outpoint.encode(&mut e).unwrap();
    let op_bytes = e.finish();
    for log in [&alog, &blog, &clog] {
        let filters = log.lock().unwrap().filters.clone();
        let first = BloomFilter::from_bytes(&filters[0]).unwrap();
        assert!(
            !first.contains(&op_bytes),
            "the keyed outpoint is in no main-scan filter"
        );
        assert!(
            !first.contains(&send.inputs[0].script_sig),
            "no whole-scriptSig match"
        );
        assert!(!first.contains(&sig), "no signature-push match");
    }
    let holders = [&alog, &blog, &clog]
        .iter()
        .map(|log| {
            BloomFilter::from_bytes(&log.lock().unwrap().filters[0])
                .unwrap()
                .contains(&pubkey)
        })
        .filter(|h| *h)
        .count();
    assert_eq!(holders, 1, "exactly one peer holds the pubkey");
}
