//! P3-A4-5 — scan hardening over in-memory peers (PLAN §5.8). Covers the
//! three §5.8 mechanisms:
//!
//! 1. **Missing-tx defence** — after a full scan, a second peer re-scans
//!    the last 2,000 blocks with a different filter partition; a txid it
//!    matched that the main scan never delivered emits
//!    [`ScanEvent::Warning`] and triggers a re-scan on a third peer.
//! 2. **Growth rescan** — the watch set grows mid-scan (`extend_watch`):
//!    the new elements go out by `filteradd` to every live peer and the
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
//! the `getdata` with a stale filter view); the defence's fresh partition
//! then surfaces it.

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

use rl_spv::bloom::BloomFilter;
use rl_spv::bloom::policy::WatchSet;
use rl_spv::scan::{ScanEvent, ScanMessage, ScanPeer, VecSink};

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

/// A [`FilterPeer`] that models the disagreement the missing-tx defence
/// exists to catch: while it holds its *first* filterload (the main
/// scan's partition) it lists `withheld` in its PMTs but never delivers
/// the tx — its node answered the `getdata` with a stale filter view.
/// From the second load onward (defence and later) it delivers
/// normally, so the defence's fresh partition surfaces the tx.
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
    };

    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&header_blocks),
        vec![Box::new(a), Box::new(b), Box::new(c)],
        watch,
        StdRng::seed_from_u64(seed),
        Box::new(|| NOW),
        0,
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

/// P3-A4-11 regression (supersedes the old partition probe): the
/// withheld tx must be recovered through the defence for **every**
/// seed. Before the fix the defence reloaded a fresh disjoint
/// partition and only peer b re-requested the window — so recovery
/// happened only when the watched element happened to land in b's ~1/3
/// share; for most seeds the tx was lost silently, with no warning.
/// Now the lone re-requesting peer loads the full element set, so
/// every seed ends with exactly one defence warning and delivery.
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
/// (its peer's node served a stale filter view); the defence's second
/// peer re-scans the trailing window with a fresh partition, surfaces
/// the tx — one `ScanEvent::Warning` — and a third peer re-scans too;
/// the tx is then delivered exactly once, and the scan finishes.
#[test]
fn disagreement_warns_and_triggers_third_rescan() {
    // The defence's full-set load (P3-A4-11) puts the watched hash160
    // on peer b (the second) for every seed, so b's fresh PMT lists the
    // withheld tx and fires the warning; seed 3 is arbitrary.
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
    };
    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&header_blocks),
        vec![Box::new(a), Box::new(b), Box::new(c)],
        watch,
        StdRng::seed_from_u64(seed),
        Box::new(|| NOW),
        0,
    )
    .unwrap();
    let mut sink = VecSink::default();
    scanner.run(&mut sink).unwrap();
    let events = &sink.0;

    // One warning, from peer b (index 1), naming the withheld txid.
    let warnings: Vec<&ScanEvent> = events
        .iter()
        .filter(|ev| matches!(ev, ScanEvent::Warning { .. }))
        .collect();
    assert_eq!(warnings.len(), 1, "exactly one warning");
    if let ScanEvent::Warning { message } = warnings[0] {
        assert!(
            message.contains("peer 1"),
            "the warning names the defence's second peer: {message}"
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

    // Load/request accounting (P3-A4-11 topology): the defence reloads
    // only its re-requesting peer b — with the full element set — and
    // the third rescan reloads only c, likewise with the full set.
    // b re-requests the trailing window; the third (c) re-requests it
    // too; a stays idle in the defence.
    {
        let g = alog.lock().unwrap();
        assert_eq!(g.filters.len(), 1, "a: initial only — idle in the defence");
        assert_eq!(g.requested.len(), 1, "a: pass 1 only, idle in the defence");
        assert_eq!(g.requested[0], (0..8).collect::<Vec<_>>());
    }
    {
        let g = blog.lock().unwrap();
        assert_eq!(g.filters.len(), 2, "b: initial + defence (full set)");
        assert_ne!(g.filters[0], g.filters[1], "b: fresh tweak");
        assert_eq!(g.requested.len(), 2, "b: pass 1 + defence window");
        assert_eq!(g.requested[0], (0..8).collect::<Vec<_>>());
        assert_eq!(
            g.requested[1],
            (0..8).collect::<Vec<_>>(),
            "b: the whole chain is inside the 2000-block window"
        );
    }
    {
        let g = clog.lock().unwrap();
        assert_eq!(g.filters.len(), 2, "c: initial + third rescan (full set)");
        assert_ne!(g.filters[0], g.filters[1], "c: fresh tweak");
        assert_eq!(g.requested.len(), 2, "c: pass 1 + third-rescan window");
        assert_eq!(g.requested[0], (0..8).collect::<Vec<_>>());
        assert_eq!(g.requested[1], (0..8).collect::<Vec<_>>());
    }

    // Delivering the special tx minted its outpoint (it pays a watched
    // hash160): the 36-byte filteradd went to every live peer.
    for (name, log) in [("a", &alog), ("b", &blog), ("c", &clog)] {
        let g = log.lock().unwrap();
        assert_eq!(
            g.added.len(),
            1,
            "{name}: one filteradd (the minted outpoint)"
        );
        assert_eq!(g.added[0].len(), 36, "{name}: outpoint wire size");
    }
}

/// P3-A4-10 false-positive fixture: a tx paying a DECOY hash160 (random
/// 20 bytes) held in peer b's DEFENCE full-set filter — a match the
/// defence load really makes, touching no watched material. Built by
/// replaying the scanner's seeded RNG exactly: initial load (all three
/// peers, disjoint split), then the defence load (P3-A4-11 — peer b
/// alone, full element set; the scanner owns the rng and the policy
/// loads are its only rng consumers).
fn fp_tx_for(seed: u64) -> Option<RawTx> {
    let watch = WatchSet {
        hash160s: vec![Hash160::from_stored([9u8; 20])],
        outpoints: Vec::new(),
    };
    let mut rng = StdRng::seed_from_u64(seed);
    let init = rl_spv::bloom::policy::load(&watch, &[0usize, 1, 2], &mut rng).ok()?;
    let defence = rl_spv::bloom::policy::load_full(&watch, &[1usize], &mut rng);
    for d in &defence.shares[0].decoys {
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
/// a decoy of the defence partition) touches no watched material, so it
/// is counted (`defence_false_positives`) — no `ScanEvent::Warning`, no
/// third-peer re-scan — while still being delivered exactly once at its
/// true height. Contrast with
/// `disagreement_warns_and_triggers_third_rescan` above, where a withheld
/// WATCHED tx still earns one warning and the third re-scan.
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
    };
    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&header_blocks),
        vec![Box::new(a), Box::new(b), Box::new(c)],
        watch,
        StdRng::seed_from_u64(SEED),
        Box::new(|| NOW),
        0,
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

    // No third re-scan: c stays idle after pass 1 (one batch request,
    // initial filter only — the defence reloads only b); b rescans once
    // (the defence).
    {
        let g = clog.lock().unwrap();
        assert_eq!(g.requested.len(), 1, "c: pass 1 only — no third re-scan");
        assert_eq!(g.filters.len(), 1, "c: initial only — never reloaded");
    }
    {
        let g = blog.lock().unwrap();
        assert_eq!(g.requested.len(), 2, "b: pass 1 + defence window");
        assert_eq!(g.filters.len(), 2, "b: initial + defence (full set)");
    }
    {
        let g = alog.lock().unwrap();
        assert_eq!(g.requested.len(), 1, "a: pass 1 only");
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
    };
    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b), Box::new(c)],
        watch,
        StdRng::seed_from_u64(11),
        Box::new(|| NOW),
        0,
    )
    .unwrap();

    // Grow the watch set right after construction: the constructor has
    // already requested batch 0 (max_requested = 7), so the affected
    // range is the whole chain so far.
    let grown = WatchSet {
        hash160s: vec![Hash160::from_stored([4u8; 20])],
        outpoints: Vec::new(),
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

    // Every live peer got the new element by filteradd (20 raw
    // hash160 bytes), and reloaded after the initial load: a and c
    // once (the growth rescan), b twice (growth + defence — the
    // full-set load, P3-A4-11).
    for (name, log, loads) in [("a", &alog, 2usize), ("b", &blog, 3), ("c", &clog, 2)] {
        let g = log.lock().unwrap();
        assert_eq!(g.added.len(), 1, "{name}: one filteradd");
        assert_eq!(g.added[0], vec![4u8; 20], "{name}: the new element");
        assert_eq!(g.filters.len(), loads, "{name}: {loads} loads");
        for w in g.filters.windows(2) {
            assert_ne!(w[0], w[1], "{name}: every load a fresh tweak");
        }
    }
    // Requested: pass 1 (all) → growth rescan 0..7 (all) → defence
    // (b only).
    {
        let g = alog.lock().unwrap();
        assert_eq!(g.requested.len(), 2, "a: pass 1 + growth");
        assert_eq!(g.requested[0], (0..8).collect::<Vec<_>>());
        assert_eq!(
            g.requested[1],
            (0..8).collect::<Vec<_>>(),
            "a: the growth re-scans everything requested so far"
        );
    }
    {
        let g = blog.lock().unwrap();
        assert_eq!(g.requested.len(), 3, "b: pass 1 + growth + defence");
        assert_eq!(g.requested[0], (0..8).collect::<Vec<_>>());
        assert_eq!(g.requested[1], (0..8).collect::<Vec<_>>());
        assert_eq!(g.requested[2], (0..8).collect::<Vec<_>>());
    }
    {
        let g = clog.lock().unwrap();
        assert_eq!(g.requested.len(), 2, "c: pass 1 + growth");
        assert_eq!(g.requested[0], (0..8).collect::<Vec<_>>());
        assert_eq!(g.requested[1], (0..8).collect::<Vec<_>>());
    }
}

/// §5.8 reload cadence: on a long scan the filters reload with a fresh
/// `nTweak` every 500 scanned blocks; the defence's initial load goes to
/// its lone re-requesting peer only (full set, P3-A4-11) — five loads
/// for peer a, six for peer b on a 1,100-block chain; b re-requests the
/// trailing window (the whole chain here).
#[test]
fn reload_cadence_every_500_blocks() {
    let n: u64 = 1100;
    let blocks = build_chain(n);
    let (a, alog) = FilterPeer::new(build_chain(n));
    let (b, blog) = FilterPeer::new(build_chain(n));
    let watch = WatchSet {
        hash160s: vec![Hash160::from_stored([1u8; 20])],
        outpoints: Vec::new(),
    };
    let mut scanner = rl_spv::scan::Scanner::new(
        mem_headers(&blocks),
        vec![Box::new(a), Box::new(b)],
        watch,
        StdRng::seed_from_u64(13),
        Box::new(|| NOW),
        0,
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

    // Loads (P3-A4-11): the defence's INITIAL load goes only to its
    // re-requesting peer (b, the first live peer other than 0); the
    // periodic 500-block reloads still cover every live peer. So
    // b: initial + two pass-1 periodic + defence full-set + two
    // defence periodic = 6; a: three pass-1 + two defence periodic = 5.
    {
        let g = alog.lock().unwrap();
        assert_eq!(
            g.filters.len(),
            5,
            "a: 3 pass-1 loads + 2 defence periodic loads"
        );
        for w in g.filters.windows(2) {
            assert_ne!(w[0], w[1], "a: every load a fresh tweak");
        }
    }
    {
        let g = blog.lock().unwrap();
        assert_eq!(
            g.filters.len(),
            6,
            "b: 3 pass-1 loads + defence full-set + 2 defence periodic loads"
        );
        for w in g.filters.windows(2) {
            assert_ne!(w[0], w[1], "b: every load a fresh tweak");
        }
    }
    // Pass 1 requests three batches per peer (500/500/100); the
    // defence's second (b) re-requests the same three (the window is
    // 2,000 blocks, wider than the chain).
    let b500: Vec<u64> = (0..500).collect();
    let b500b: Vec<u64> = (500..1000).collect();
    let btail: Vec<u64> = (1000..1100).collect();
    {
        let g = alog.lock().unwrap();
        assert_eq!(g.requested.len(), 3, "a: pass 1 batches only");
        assert_eq!(g.requested[0], b500);
        assert_eq!(g.requested[1], b500b);
        assert_eq!(g.requested[2], btail);
    }
    {
        let g = blog.lock().unwrap();
        assert_eq!(g.requested.len(), 6, "b: pass 1 + defence batches");
        assert_eq!(g.requested[0], b500);
        assert_eq!(g.requested[1], b500b);
        assert_eq!(g.requested[2], btail);
        assert_eq!(
            g.requested[3], b500,
            "b: the defence re-scans from the window start"
        );
        assert_eq!(g.requested[4], b500b);
        assert_eq!(g.requested[5], btail);
    }
}
