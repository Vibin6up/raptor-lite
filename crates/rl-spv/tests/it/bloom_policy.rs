//! P3-A4-2 scan privacy policy (PLAN §5.8) — proptests.
//!
//! - partitions cover every real element exactly once;
//! - decoys never collide with real elements and are unique across shares;
//! - no two shares carry the same full element set;
//! - two loads never carry the same full set;
//! - `reload_due` boundaries (every 500 scanned blocks / on reconnect);
//! - P4-A2-3 (Fable F24): the element split is stable under the wallet's
//!   partition key — 20 reloads hand each peer only its 1/n share, the two
//!   peers' sets stay disjoint, and every real element still sits in some
//!   peer's filter (no lost receive); with two mempool peers the split is
//!   the same single share (Fable F26), not both peers;
//! - a load's filters wire their elements into BIP37 filters sized at the
//!   per-transaction 2 % budget (padded to the minimum design count + the
//!   derived per-element rate);
//! - the scan filters hold that budget against typical Raptoreum tx items
//!   and sit at design fill on load (P3-A4-8 — the per-element 2 % sizing
//!   delivered ~100 % of txs; sized-but-empty headroom starved it to ~0.04 %).

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::{BTreeMap, HashMap, HashSet};

use proptest::prelude::*;
use rand::SeedableRng;
use rand::rngs::StdRng;
use rl_primitives::tx::OutPoint;
use rl_primitives::{Hash160, Hash256};
use rl_spv::bloom::BLOOM_UPDATE_NONE;
use rl_spv::bloom::BloomFilter;
use rl_spv::bloom::policy::{
    DEFAULT_FP_RATE, MIN_SCAN_FILTER_ELEMENTS, MIN_SCAN_PEERS, PolicyError, RELOAD_EVERY_BLOCKS,
    ScanLoad, TYPICAL_ITEMS_PER_TX, WatchSet, canonical_order, endpoint_rank, load, mempool_load,
    mempool_load_in, mempool_pair_offset, mempool_relay_partners, partition, per_element_fp_rate,
    reload_due, share_of,
};

// P4-A2-3 (Fable F24): fixed partition key for these tests — any 32 bytes
// work; the tests exercise stability of the split, not secrecy of the key.
const KEY: [u8; 32] = [7u8; 32];
// A different wallet's key (correlation tests).
const KEY_B: [u8; 32] = [9u8; 32];

fn seeded(seed: u64) -> StdRng {
    StdRng::seed_from_u64(seed)
}

/// Wire bytes of an outpoint: 32-byte txid (stored order) + 4-byte LE vout —
/// the exact layout `rl_primitives::OutPoint::encode` writes (spec 04).
fn outpoint_bytes(o: &OutPoint) -> Vec<u8> {
    let mut b = Vec::with_capacity(36);
    b.extend_from_slice(o.txid.as_bytes());
    b.extend_from_slice(&o.vout.to_le_bytes());
    b
}

fn set_bytes(set: &WatchSet) -> Vec<Vec<u8>> {
    let mut v = Vec::with_capacity(set.len());
    for h in &set.hash160s {
        v.push(h.as_bytes().to_vec());
    }
    for o in &set.outpoints {
        v.push(outpoint_bytes(o));
    }
    v.sort();
    v
}

/// Every filter element of a load (reals + decoys, all shares), sorted.
fn full_set_bytes(load: &ScanLoad<usize>) -> Vec<Vec<u8>> {
    let mut v = Vec::new();
    for s in &load.shares {
        for h in &s.hash160s {
            v.push(h.as_bytes().to_vec());
        }
        for o in &s.outpoints {
            v.push(outpoint_bytes(o));
        }
        for d in &s.decoys {
            v.push(d.as_bytes().to_vec());
        }
    }
    v.sort();
    v
}

fn watch_set() -> impl Strategy<Value = WatchSet> {
    (
        proptest::collection::vec(any::<[u8; 20]>(), 0..=12),
        proptest::collection::vec((any::<[u8; 32]>(), any::<u32>()), 0..=8),
    )
        .prop_map(|(h, o)| WatchSet {
            hash160s: h.into_iter().map(Hash160::from_stored).collect(),
            outpoints: o
                .into_iter()
                .map(|(t, v)| OutPoint {
                    txid: Hash256::from_stored(t),
                    vout: v,
                })
                .collect(),
            keyed: Default::default(),
            pubkeys: Vec::new(),
        })
}

fn fixed_set() -> WatchSet {
    WatchSet {
        hash160s: (0..4).map(|i| Hash160::of(&[i; 20])).collect(),
        outpoints: (0u32..3)
            .map(|i| OutPoint {
                txid: Hash256::of(&[(i + 4) as u8; 32]),
                vout: i,
            })
            .collect(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    }
}

proptest::proptest! {
    /// Every real element lands in exactly one partition: the multiset of
    /// elements over all shares equals the multiset of the WatchSet.
    #[test]
    fn partitions_cover_every_element_exactly_once(
        set in watch_set(),
        n_peers in 2usize..=5,
        seed in any::<u64>(),
    ) {
        prop_assume!(!set.is_empty());
        let peers: Vec<usize> = (0..n_peers).collect();
        let shares = partition(&set, &peers, &KEY, &mut seeded(seed)).unwrap();
        prop_assert_eq!(shares.len(), n_peers);
        let mut all: Vec<Vec<u8>> = Vec::new();
        for s in &shares {
            for h in &s.hash160s {
                all.push(h.as_bytes().to_vec());
            }
            for o in &s.outpoints {
                all.push(outpoint_bytes(o));
            }
        }
        all.sort();
        prop_assert_eq!(all, set_bytes(&set));
    }

    /// Decoys never collide with real elements; they are unique across all
    /// shares; every share is padded to the same element count.
    #[test]
    fn decoys_never_collide_with_real_elements(
        set in watch_set(),
        n_peers in 2usize..=5,
        seed in any::<u64>(),
    ) {
        prop_assume!(!set.is_empty());
        let peers: Vec<usize> = (0..n_peers).collect();
        let shares = partition(&set, &peers, &KEY, &mut seeded(seed)).unwrap();
        let reals: HashSet<[u8; 20]> = set.hash160s.iter().map(|h| *h.as_bytes()).collect();
        let mut seen_decoys: HashSet<[u8; 20]> = HashSet::new();
        let common = shares[0].element_count();
        for s in &shares {
            prop_assert_eq!(s.element_count(), common);
            for d in &s.decoys {
                prop_assert!(!reals.contains(d.as_bytes()), "decoy collides with a real element");
                prop_assert!(seen_decoys.insert(*d.as_bytes()), "duplicate decoy across shares");
            }
        }
    }

    /// No two shares ever carry the same full element set (reals are
    /// disjoint by construction; decoys are globally unique).
    #[test]
    fn no_two_shares_carry_the_same_full_set(
        set in watch_set(),
        n_peers in 2usize..=5,
        seed in any::<u64>(),
    ) {
        prop_assume!(!set.is_empty());
        let peers: Vec<usize> = (0..n_peers).collect();
        let shares = partition(&set, &peers, &KEY, &mut seeded(seed)).unwrap();
        for i in 0..shares.len() {
            for j in (i + 1)..shares.len() {
                let a = share_bytes(&shares[i]);
                let b = share_bytes(&shares[j]);
                prop_assert_ne!(a, b);
            }
        }
    }

    /// Two loads of the same set never present the same full element set
    /// under the same tweak: either the element multiset (reals + decoys)
    /// differs or the fresh random nTweak does. With a perfectly balanced
    /// split no decoys are needed and the element sets are legitimately
    /// identical — the fresh tweak is what keeps the loads uncorrelated.
    #[test]
    fn two_loads_carry_different_full_sets(
        set in watch_set(),
        n_peers in 2usize..=4,
        seed in any::<u64>(),
    ) {
        prop_assume!(!set.is_empty());
        let peers: Vec<usize> = (0..n_peers).collect();
        let a = load(&set, &peers, &KEY, &mut seeded(seed)).unwrap();
        let b = load(&set, &peers, &KEY, &mut seeded(seed.wrapping_add(1))).unwrap();
        prop_assert!(
            full_set_bytes(&a) != full_set_bytes(&b) || a.n_tweak != b.n_tweak,
            "two loads carry the same full set under the same tweak"
        );
    }

    /// `reload_due` with no reconnect flips exactly at 500 scanned blocks.
    #[test]
    fn reload_due_boundary_is_exact(blocks in any::<u64>()) {
        prop_assert_eq!(reload_due(blocks, false), blocks >= RELOAD_EVERY_BLOCKS);
    }

    /// A reconnect always triggers a reload, regardless of block count.
    #[test]
    fn reconnect_always_reloads(blocks in any::<u64>()) {
        prop_assert!(reload_due(blocks, true));
    }
}

fn share_bytes(s: &rl_spv::bloom::policy::Share<usize>) -> Vec<Vec<u8>> {
    let mut v = Vec::new();
    for h in &s.hash160s {
        v.push(h.as_bytes().to_vec());
    }
    for o in &s.outpoints {
        v.push(outpoint_bytes(o));
    }
    for d in &s.decoys {
        v.push(d.as_bytes().to_vec());
    }
    v.sort();
    v
}

#[test]
fn reload_due_boundaries() {
    assert!(!reload_due(0, false));
    assert!(!reload_due(RELOAD_EVERY_BLOCKS - 1, false));
    assert!(reload_due(RELOAD_EVERY_BLOCKS, false));
    assert!(reload_due(RELOAD_EVERY_BLOCKS + 1, false));
    assert!(reload_due(u64::MAX, false));
    assert!(reload_due(0, true));
    assert!(reload_due(RELOAD_EVERY_BLOCKS, true));
}

#[test]
fn too_few_peers_are_rejected() {
    let set = fixed_set();
    let none: Vec<usize> = Vec::new();
    assert!(matches!(
        partition(&set, &none, &KEY, &mut seeded(7)),
        Err(PolicyError::TooFewPeers { .. })
    ));
    assert_eq!(
        partition(&set, &[0], &KEY, &mut seeded(7)),
        Err(PolicyError::TooFewPeers {
            have: 1,
            min: MIN_SCAN_PEERS
        })
    );
}

#[test]
fn empty_watchset_produces_no_shares() {
    let set = WatchSet::default();
    let shares = partition(&set, &[0usize, 1, 2], &KEY, &mut seeded(1)).unwrap();
    assert!(shares.is_empty());
    let load = load(&set, &[0usize, 1, 2], &KEY, &mut seeded(1)).unwrap();
    assert!(load.shares.is_empty());
}

/// P4-A2-3 (Fable F24): the element assignment is a pure function of
/// (key, elements, peer count) — stable across reloads and process runs.
/// Same key, different rng seeds: every real element stays on the very
/// same peer. Same key AND seed: the shares are bit-identical (decoys
/// included). A different wallet key decorrelates the split.
#[test]
fn same_key_gives_same_split_across_reloads() {
    let set = fixed_set();
    let peers = vec![0usize, 1, 2];

    // Same key, different rng seeds: identical real-element assignment.
    let a = partition(&set, &peers, &KEY, &mut seeded(42)).unwrap();
    let b = partition(&set, &peers, &KEY, &mut seeded(43)).unwrap();
    for i in 0..peers.len() {
        assert_eq!(
            a[i].hash160s, b[i].hash160s,
            "hash160 assignment moved between loads"
        );
        assert_eq!(
            a[i].outpoints, b[i].outpoints,
            "outpoint assignment moved between loads"
        );
    }

    // Same key AND seed: the whole share list reproduces bit-for-bit.
    let c = partition(&set, &peers, &KEY, &mut seeded(42)).unwrap();
    assert_eq!(a, c, "same key+seed must reproduce the exact shares");

    // A different wallet's key: the split decorrelates (all seven elements
    // would need to land on the same peers by chance — pinned data).
    let d = partition(&set, &peers, &KEY_B, &mut seeded(42)).unwrap();
    let same = (0..peers.len())
        .all(|i| a[i].hash160s == d[i].hash160s && a[i].outpoints == d[i].outpoints);
    assert!(
        !same,
        "two different keys produced the identical element split"
    );
}

/// P4-A2-3 (Fable F24): `share_of` is deterministic, always in range,
/// key-sensitive, and spreads many elements over every peer.
#[test]
fn share_of_is_stable_in_range_and_key_sensitive() {
    let elements: Vec<Vec<u8>> = (0u64..64).map(|i| i.to_le_bytes().to_vec()).collect();
    for n in 2..=5usize {
        let first: Vec<usize> = elements.iter().map(|e| share_of(&KEY, e, n)).collect();
        for e in &elements {
            assert_eq!(share_of(&KEY, e, n), share_of(&KEY, e, n));
            assert!(share_of(&KEY, e, n) < n, "share out of range");
        }
        assert_eq!(
            first,
            elements
                .iter()
                .map(|e| share_of(&KEY, e, n))
                .collect::<Vec<_>>()
        );
        // A different key changes the assignment somewhere in 64 elements.
        let other: Vec<usize> = elements.iter().map(|e| share_of(&KEY_B, e, n)).collect();
        assert_ne!(first, other, "two keys agree on all 64 elements (n={n})");
        // Every peer carries at least one of the 64 elements.
        let counts: Vec<usize> = (0..n)
            .map(|p| first.iter().filter(|&&x| x == p).count())
            .collect();
        assert!(
            counts.iter().all(|&c| c > 0),
            "peer with no element (n={n}): {counts:?}"
        );
    }
}

/// P4-A2-3 (Fable F24): over 20 reloads (fresh rng each time) every peer
/// has seen only its own 1/n share of the real elements — a persistent
/// peer never learns more than its share, however the decoys rotate.
#[test]
fn after_20_reloads_each_peer_sees_only_its_share() {
    let set = fixed_set(); // 4 hash160s + 3 outpoints = 7 real elements
    for n in 2..=4usize {
        let peers: Vec<usize> = (0..n).collect();
        // Each element's share under the fixed key (what a peer MAY see).
        let mut expected: Vec<HashSet<Vec<u8>>> = vec![HashSet::new(); n];
        for h in &set.hash160s {
            expected[share_of(&KEY, h.as_bytes(), n)].insert(h.as_bytes().to_vec());
        }
        for o in &set.outpoints {
            let b = outpoint_bytes(o);
            expected[share_of(&KEY, &b, n)].insert(b.to_vec());
        }
        // What each peer actually SEES across 20 reloads.
        let mut seen: Vec<HashSet<Vec<u8>>> = vec![HashSet::new(); n];
        for k in 0..20u64 {
            let load = load(&set, &peers, &KEY, &mut seeded(k)).unwrap();
            assert_eq!(load.shares.len(), n);
            for s in &load.shares {
                for h in &s.hash160s {
                    seen[s.peer].insert(h.as_bytes().to_vec());
                }
                for o in &s.outpoints {
                    seen[s.peer].insert(outpoint_bytes(o).to_vec());
                }
            }
        }
        for p in 0..n {
            assert_eq!(
                seen[p], expected[p],
                "peer {p} (n={n}) saw outside its 1/{n} share over 20 reloads"
            );
        }
    }
}

/// P4-A2-3: with two peers the real-element sets of the two shares are
/// disjoint and their union is exactly the watch set.
#[test]
fn two_peers_get_disjoint_real_element_sets() {
    let set = fixed_set();
    let peers = vec![0usize, 1];
    let shares = partition(&set, &peers, &KEY, &mut seeded(11)).unwrap();

    let h0: HashSet<[u8; 20]> = shares[0].hash160s.iter().map(|h| *h.as_bytes()).collect();
    let h1: HashSet<[u8; 20]> = shares[1].hash160s.iter().map(|h| *h.as_bytes()).collect();
    assert!(h0.is_disjoint(&h1), "hash160 in both peers' filters");
    let all_h: HashSet<[u8; 20]> = set.hash160s.iter().map(|h| *h.as_bytes()).collect();
    assert_eq!(h0.union(&h1).copied().collect::<HashSet<_>>(), all_h);

    let o0: HashSet<Vec<u8>> = shares[0]
        .outpoints
        .iter()
        .map(outpoint_bytes)
        .map(|b| b.to_vec())
        .collect();
    let o1: HashSet<Vec<u8>> = shares[1]
        .outpoints
        .iter()
        .map(outpoint_bytes)
        .map(|b| b.to_vec())
        .collect();
    assert!(o0.is_disjoint(&o1), "outpoint in both peers' filters");
    let all_o: HashSet<Vec<u8>> = set
        .outpoints
        .iter()
        .map(outpoint_bytes)
        .map(|b| b.to_vec())
        .collect();
    assert_eq!(o0.union(&o1).cloned().collect::<HashSet<_>>(), all_o);
}

/// P4-A2-3 (no lost receive): every real element of the watch set still
/// sits in at least one peer's filter, so a tx touching any of them is
/// delivered by whoever carries it.
#[test]
fn every_real_element_sits_in_some_filter() {
    for n in 2..=4usize {
        let peers: Vec<usize> = (0..n).collect();
        let set = fixed_set();
        let load = load(&set, &peers, &KEY, &mut seeded(n as u64)).unwrap();
        let filters = load.filters();
        assert_eq!(filters.len(), n);
        for h in &set.hash160s {
            assert!(
                filters.iter().any(|f| f.contains(h.as_bytes())),
                "hash160 missing from every peer's filter"
            );
        }
        for o in &set.outpoints {
            let b = outpoint_bytes(o);
            assert!(
                filters.iter().any(|f| f.contains(&b)),
                "outpoint missing from every peer's filter"
            );
        }
    }
}

/// P4-A2-3 (Fable F26): with EXACTLY two mempool peers each element lands
/// on its single stable share — the scan load's split, not both peers.
/// With three peers the §5.9 second-relay rule still puts every element on
/// exactly two adjacent peers.
#[test]
fn mempool_two_peers_use_the_single_share_split() {
    let set = fixed_set();

    // Two peers: identical assignment to the scan partition (F26), and
    // each element on exactly ONE share.
    let load2 = mempool_load(&set, 2, &KEY, &mut seeded(5));
    assert_eq!(load2.shares.len(), 2);
    let parts = partition(&set, &[0usize, 1], &KEY, &mut seeded(5)).unwrap();
    for (p, (ls, ps)) in load2.shares.iter().zip(&parts).enumerate() {
        assert_eq!(ls.hash160s, ps.hash160s, "share {p} hash160s");
        assert_eq!(ls.outpoints, ps.outpoints, "share {p} outpoints");
    }
    // Each real element on exactly ONE of the two shares.
    let mut seen_h: HashSet<[u8; 20]> = HashSet::new();
    for s in &load2.shares {
        for h in &s.hash160s {
            assert!(
                seen_h.insert(*h.as_bytes()),
                "hash160 on both mempool peers"
            );
        }
    }
    assert_eq!(seen_h.len(), set.hash160s.len());
    let mut seen_o: HashSet<Vec<u8>> = HashSet::new();
    for s in &load2.shares {
        for o in &s.outpoints {
            let b = outpoint_bytes(o);
            assert!(seen_o.insert(b.to_vec()), "outpoint on both mempool peers");
        }
    }
    assert_eq!(seen_o.len(), set.outpoints.len());

    // Three peers: every element on exactly two (adjacent) shares — the
    // second-relay rule the Pending status needs.
    let load3 = mempool_load(&set, 3, &KEY, &mut seeded(6));
    assert_eq!(load3.shares.len(), 3);
    let mut occ_h: HashMap<[u8; 20], u32> = HashMap::new();
    for s in &load3.shares {
        for h in &s.hash160s {
            *occ_h.entry(*h.as_bytes()).or_insert(0) += 1;
        }
    }
    assert_eq!(occ_h.len(), set.hash160s.len());
    assert!(
        occ_h.values().all(|&c| c == 2),
        "hash160 not on exactly two peers: {occ_h:?}"
    );
    let mut occ_o: HashMap<Vec<u8>, u32> = HashMap::new();
    for s in &load3.shares {
        for o in &s.outpoints {
            *occ_o.entry(outpoint_bytes(o).to_vec()).or_insert(0) += 1;
        }
    }
    assert_eq!(occ_o.len(), set.outpoints.len());
    assert!(
        occ_o.values().all(|&c| c == 2),
        "outpoint not on exactly two peers: {occ_o:?}"
    );
}

/// A watch set large enough that every share of a 2-4 peer split gets
/// elements (40 hash160s + 10 outpoints).
fn wide_set() -> WatchSet {
    WatchSet {
        hash160s: (0u8..40).map(|i| Hash160::of(&[i, 0x43, 0x16])).collect(),
        outpoints: (0u32..10)
            .map(|i| OutPoint {
                txid: Hash256::of(&i.to_le_bytes()),
                vout: i,
            })
            .collect(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    }
}

/// Each real element's holders (share indexes, ascending), keyed by its
/// wire bytes.
fn holders_of(load: &ScanLoad<usize>) -> BTreeMap<Vec<u8>, Vec<usize>> {
    let mut m: BTreeMap<Vec<u8>, Vec<usize>> = BTreeMap::new();
    for (i, s) in load.shares.iter().enumerate() {
        for h in &s.hash160s {
            m.entry(h.as_bytes().to_vec()).or_default().push(i);
        }
        for o in &s.outpoints {
            m.entry(outpoint_bytes(o)).or_default().push(i);
        }
    }
    m
}

/// P6-V43 (finding 049): an element's two mempool holders sit in different
/// /16s when the cohort allows, without giving any peer more of the watch
/// set — every peer still holds exactly two of the n shares, so none holds
/// it all. Where that bound leaves no fully diverse choice (three peers, two
/// in one /16: the odd peer would have to hold every element) one share's
/// pair stays in one /16; all in one /16 still gives every element two
/// holders; two peers keep the one-holder split whatever their /16s.
#[test]
fn mempool_pairs_prefer_different_sixteens() {
    let set = wide_set();
    let total = set.len();

    // n = 4, two /16s, the canonical order puts each /16's peers side by
    // side (A A B B): the successor pair kept half the shares inside one
    // /16 (pre-V43); now every element's two holders differ.
    let nets4 = [1u64, 1, 2, 2];
    let load4 = mempool_load_in(&set, &nets4, &KEY, &mut seeded(11));
    let h4 = holders_of(&load4);
    assert_eq!(h4.len(), total);
    for (e, hs) in &h4 {
        assert_eq!(hs.len(), 2, "element {e:?}: holders {hs:?}");
        assert_ne!(
            nets4[hs[0]], nets4[hs[1]],
            "element {e:?} held inside one /16: {hs:?}"
        );
    }
    assert_eq!(mempool_pair_offset(&nets4), 2);
    // The interleaved order (A B A B) is diverse with the successor.
    assert_eq!(mempool_pair_offset(&[1, 2, 1, 2]), 1);
    // Privacy bound: each peer holds two shares' worth — never the set.
    for s in &load4.shares {
        assert!(s.hash160s.len() + s.outpoints.len() < total);
    }
    let held: usize = load4
        .shares
        .iter()
        .map(|s| s.hash160s.len() + s.outpoints.len())
        .sum();
    assert_eq!(held, 2 * total, "every element on exactly two peers");
    assert_eq!(
        mempool_relay_partners(&load4),
        vec![vec![2], vec![3], vec![0], vec![1]],
        "A1-B1 and A2-B2 share items, the same-/16 peers do not"
    );

    // n = 3 with two peers in one /16, in each position: two holders per
    // element, the odd /16's peer never holds every element, and of the
    // three holder pairs (one per share) at most one sits in one /16.
    for nets3 in [[1u64, 1, 2], [1, 2, 1], [2, 1, 1]] {
        let load3 = mempool_load_in(&set, &nets3, &KEY, &mut seeded(12));
        let h3 = holders_of(&load3);
        assert_eq!(h3.len(), total);
        assert!(h3.values().all(|hs| hs.len() == 2), "{nets3:?}");
        let odd = (0..3)
            .find(|&i| nets3.iter().filter(|&&n| n == nets3[i]).count() == 1)
            .unwrap();
        let s = &load3.shares[odd];
        assert!(
            s.hash160s.len() + s.outpoints.len() < total,
            "{nets3:?}: the odd /16's peer holds the whole watch set"
        );
        let pairs: HashSet<&Vec<usize>> = h3.values().collect();
        assert_eq!(pairs.len(), 3, "{nets3:?}: one pair per share");
        let same: usize = pairs
            .iter()
            .filter(|hs| nets3[hs[0]] == nets3[hs[1]])
            .count();
        assert_eq!(same, 1, "{nets3:?}: only the bound's one same-/16 pair");
    }

    // All one /16 (a local harness): still two holders each (successor).
    let load1 = mempool_load_in(&set, &[5, 5, 5], &KEY, &mut seeded(13));
    assert!(holders_of(&load1).values().all(|hs| hs.len() == 2));
    assert_eq!(mempool_pair_offset(&[5, 5, 5]), 1);

    // Two peers: one holder per element whatever their /16s, and no relay
    // partner at all — the watcher's one-peer case.
    for nets2 in [[1u64, 2], [3, 3]] {
        let load2 = mempool_load_in(&set, &nets2, &KEY, &mut seeded(14));
        assert!(holders_of(&load2).values().all(|hs| hs.len() == 1));
        assert_eq!(mempool_relay_partners(&load2), vec![Vec::<usize>::new(); 2]);
    }
}

#[test]
fn scan_load_filters_wire_elements_at_scan_sizing() {
    assert_eq!(DEFAULT_FP_RATE, 0.02);
    let set = fixed_set();
    let load = load(&set, &[0usize, 1], &KEY, &mut seeded(42)).unwrap();
    let filters = load.filters();
    assert_eq!(filters.len(), load.shares.len());
    for (share, f) in load.shares.iter().zip(&filters) {
        assert_eq!(f.n_tweak(), load.n_tweak);
        assert_eq!(f.flags(), BLOOM_UPDATE_NONE);
        assert!(f.within_size_constraints());
        // Sizing: the padded element count (>= minimum design count), at the
        // per-tx-derived rate.
        assert!(
            share.element_count() as u32 >= MIN_SCAN_FILTER_ELEMENTS,
            "share not padded to the minimum design count"
        );
        let sized = BloomFilter::new(
            share.element_count() as u32,
            per_element_fp_rate(load.shares.len()),
            load.n_tweak,
            BLOOM_UPDATE_NONE,
        );
        assert_eq!(f.data().len(), sized.data().len());
        assert_eq!(f.n_hash_funcs(), sized.n_hash_funcs());
        for h in &share.hash160s {
            assert!(f.contains(h.as_bytes()), "real hash160 missing from filter");
        }
        for o in &share.outpoints {
            assert!(
                f.contains(&outpoint_bytes(o)),
                "real outpoint missing from filter"
            );
        }
        for d in &share.decoys {
            assert!(f.contains(d.as_bytes()), "decoy missing from filter");
        }
    }
}

/// P3-A4-8: the per-element rate must invert back to the 2 % per-tx budget
/// for a typical tx screened by all shares, and more peers must shrink the
/// per-element rate (the budget is split across peers).
#[test]
fn per_element_rate_gives_per_tx_budget() {
    for shares in [2usize, 4, 8] {
        let p = per_element_fp_rate(shares);
        assert!(p > 0.0 && p < DEFAULT_FP_RATE);
        let implied = 1.0 - (1.0 - p).powf((shares as u32 * TYPICAL_ITEMS_PER_TX) as f64);
        assert!(
            (0.015..=0.025).contains(&implied),
            "shares {shares}: implied per-tx rate {implied}"
        );
    }
    assert!(per_element_fp_rate(8) < per_element_fp_rate(4));
    assert!(per_element_fp_rate(4) < per_element_fp_rate(2));
}

/// Fraction of `n_tx` random [`TYPICAL_ITEMS_PER_TX`]-item transactions that
/// at least one item matches in at least one filter — Core's per-tx
/// false-positive definition (`IsRelevantAndUpdate`, src/bloom.cpp:210
/// @458a069: the txid, every prevout, every script push; match on ANY item;
/// we union what all peers relay). Items are random 20-byte data pushes —
/// a collision with a real element has negligible probability, so every
/// counted match is a false positive.
fn measured_tx_fp_rate(filters: &[BloomFilter], seed: u64, n_tx: u32) -> f64 {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut fp = 0u32;
    for _ in 0..n_tx {
        let mut tx_fp = false;
        for _ in 0..TYPICAL_ITEMS_PER_TX {
            let mut item = [0u8; 20];
            rng.fill_bytes(&mut item);
            if filters.iter().any(|f| f.contains(&item)) {
                tx_fp = true;
                break; // Core returns true at the first matching item
            }
        }
        if tx_fp {
            fp += 1;
        }
    }
    fp as f64 / n_tx as f64
}

/// Fraction of `n` random non-member 20-byte keys a single filter reports
/// (its measured per-element false-positive rate). A filter sized for and
/// filled with `n_elements` items realizes its design rate here; a filter
/// sized for a larger count but left under-filled measures far below it —
/// the signal the design-fill regression test pins (P3-A4-8).
fn measured_element_fp_rate(f: &BloomFilter, seed: u64, n: u32) -> f64 {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut fp = 0u32;
    for _ in 0..n {
        let mut k = [0u8; 20];
        rng.fill_bytes(&mut k);
        if f.contains(&k) {
            fp += 1;
        }
    }
    fp as f64 / n as f64
}

/// P3-A4-8 regression: a filter of the size a small wallet really uses —
/// `fixed_set()` (4 hash160s + 3 outpoints) partitioned across 4 scan
/// peers, each share padded with decoys to [`MIN_SCAN_FILTER_ELEMENTS`] —
/// must false-positive *near* the 2 % per-tx privacy target against typical
/// Raptoreum tx items. The two failure regimes bound it: the original
/// per-element 2 % sizing delivered ~100 % of txs (probe 208900–209400:
/// 4,625 FPs in 501 blocks), and leaving the filter under-filled (empty
/// headroom) starved it to ~0.04 % (2 FPs), destroying the privacy cover.
#[test]
fn scan_filters_hold_per_tx_fp_target() {
    let set = fixed_set();
    let peers = [0usize, 1, 2, 3];
    let load = load(&set, &peers, &KEY, &mut seeded(7)).unwrap();
    let filters = load.filters();
    let rate = measured_tx_fp_rate(&filters, 99, 12_000);
    assert!(
        (0.005..=0.05).contains(&rate),
        "full-filter per-tx fp rate {rate} not near the 2 % privacy target"
    );
}

/// P3-A4-8: a handful of `filteradd`s before the next reload (a small wallet
/// mints only a few outpoints in a 500-block cycle) nudges a full filter's
/// realized rate *up* — more cover, never less — and keeps it inside the
/// delivery band rather than collapsing toward the starved ~0.04 % of the
/// under-filled (empty-headroom) sizing.
#[test]
fn scan_filters_stay_in_band_after_filteradds() {
    let set = fixed_set();
    let peers = [0usize, 1, 2, 3];
    let load = load(&set, &peers, &KEY, &mut seeded(7)).unwrap();
    let mut filters = load.filters();
    let mut rng = StdRng::seed_from_u64(100);
    for f in &mut filters {
        for _ in 0..4 {
            let mut e = [0u8; 20];
            rng.fill_bytes(&mut e);
            f.insert(&e);
        }
    }
    let rate = measured_tx_fp_rate(&filters, 99, 12_000);
    assert!(
        (0.005..=0.20).contains(&rate),
        "per-tx fp rate {rate} outside [0.5%, 20%] after a few filteradds"
    );
}

/// P3-A4-8 (operator-required): a share's scan filter must sit *at its
/// design fill* on load — every share is padded to at least
/// [`MIN_SCAN_FILTER_ELEMENTS`] and the filter is sized for, and fully
/// filled with, exactly that many elements. A filter sized for a larger count
/// but left short (the empty-headroom regression) realizes a per-element rate
/// far below the design target; the measured rate therefore pins the fill.
#[test]
fn scan_filters_sit_at_design_fill_on_load() {
    let set = fixed_set();
    let peers = [0usize, 1, 2, 3];
    let load = load(&set, &peers, &KEY, &mut seeded(7)).unwrap();
    let design = per_element_fp_rate(load.shares.len());
    for (k, share) in load.shares.iter().enumerate() {
        let ec = share.element_count();
        assert!(
            ec as u32 >= MIN_SCAN_FILTER_ELEMENTS,
            "share {k} has {ec} elements, below the minimum design count"
        );
        let f = share.scan_filter(load.n_tweak, design);
        // Sized for exactly the padded element count: same wire shape as a
        // filter built straight from that count (not a shorter one).
        let sized = BloomFilter::new(ec as u32, design, load.n_tweak, BLOOM_UPDATE_NONE);
        assert_eq!(f.data().len(), sized.data().len());
        assert_eq!(f.n_hash_funcs(), sized.n_hash_funcs());
        // Fully filled ⇒ the measured per-element rate sits within the design
        // band; an under-filled filter collapses far below it (~0.04 % per tx).
        let realized = measured_element_fp_rate(&f, 1000 + k as u64, 600_000);
        assert!(
            (0.4 * design..=2.5 * design).contains(&realized),
            "share {k} realized per-element rate {realized} outside [0.4x,2.5x] of design {design}"
        );
    }
}

/// P4-A2-4 (the `filterload_bytes` record): the bytes ACTUALLY SENT per
/// `filterload` are the whole payload — the compact-size-prefixed filter
/// data plus `nHashFuncs`, `nTweak`, `nFlags` — not the raw filter bits
/// alone. This pins `BloomFilter::to_bytes` (what the scanner records in
/// `LoadTrace.bytes`, and what `TcpScanPeer::load_filter` writes to the
/// socket) on both sides of the 253-byte compact-size expansion point.
#[test]
fn filterload_wire_size_counts_every_sent_byte() {
    // Wallet-sized share filters (data < 253 → one-byte cs prefix).
    let set = fixed_set();
    let peers = [0usize, 1];
    let load = load(&set, &peers, &KEY, &mut seeded(3)).unwrap();
    assert!(!load.filters().is_empty());
    for f in load.filters() {
        assert!(
            f.data().len() < 253,
            "wallet-sized share must stay under 253 data bytes ({} )",
            f.data().len()
        );
        assert_eq!(
            f.to_bytes().len(),
            f.data().len() + 1 + 4 + 4 + 1,
            "wire size = cs(1) + data + nHashFuncs + nTweak + nFlags"
        );
    }
    // A filter sized past the expansion point (data ≥ 253 → 0xFD three-byte
    // cs prefix): the extra two prefix bytes are part of what is sent.
    let big = BloomFilter::new(300, DEFAULT_FP_RATE, 0, BLOOM_UPDATE_NONE);
    let dl = big.data().len();
    assert!(
        (253..=0xFFFF).contains(&dl),
        "n=300 @ {}% must land in the 0xFD prefix form, got {} data bytes",
        DEFAULT_FP_RATE,
        dl
    );
    assert_eq!(
        big.to_bytes().len(),
        dl + 3 + 4 + 4 + 1,
        "wide filter: cs(0xFD, 2 bytes) + data + nHashFuncs + nTweak + nFlags"
    );
}

/// P4F-14 (finding 022): a peer's share depends on its IDENTITY, not on
/// the order its connection was established. Peers are ordered by
/// `HMAC(key, "host:port")` before partitioning (`canonical_order`), so
/// the same peer set yields the same per-endpoint split no matter which
/// connect order the session observed — and swapping one endpoint for a
/// different one changes the split (shares follow identity, not slots).
#[test]
fn shares_follow_endpoint_identity_not_connect_order() {
    let a = "192.0.2.10:10226".to_string();
    let b = "198.51.100.4:10226".to_string();
    let c = "203.0.113.7:10226".to_string();
    let d = "192.0.2.99:10226".to_string();

    // Two observations of the same peer set, in different connect
    // orders (a non-reversal permutation, so no order-based scheme
    // coincidentally agrees).
    let connect_1 = vec![a.clone(), b.clone(), c.clone(), d.clone()];
    let connect_2 = vec![c.clone(), a.clone(), d.clone(), b.clone()];
    assert_ne!(connect_1, connect_2);

    // Per-endpoint real elements for one connect order: peers sorted by
    // `canonical_order`, then the usual position-based split.
    let shares_for = |connect: &Vec<String>| -> BTreeMap<String, Vec<[u8; 20]>> {
        let ord = canonical_order(&KEY, connect);
        let canonical: Vec<&String> = ord.iter().map(|&i| &connect[i]).collect();
        let set = fixed_set();
        let load = load(&set, &canonical, &KEY, &mut seeded(11)).unwrap();
        let mut m = BTreeMap::new();
        for (i, share) in load.shares.iter().enumerate() {
            let mut hs: Vec<[u8; 20]> = share.hash160s.iter().map(|h| *h.as_bytes()).collect();
            hs.sort();
            m.insert(canonical[i].clone(), hs);
        }
        m
    };

    let s1 = shares_for(&connect_1);
    let s2 = shares_for(&connect_2);
    assert_eq!(
        s1, s2,
        "same peer set, different connect order → same shares"
    );

    // The canonical position of every endpoint agrees between the two
    // observations (the rank within `ord`, not the connect slot).
    let pos1: BTreeMap<&str, usize> = canonical_order(&KEY, &connect_1)
        .iter()
        .enumerate()
        .map(|(rank, &i)| (connect_1[i].as_str(), rank))
        .collect();
    let pos2: BTreeMap<&str, usize> = canonical_order(&KEY, &connect_2)
        .iter()
        .enumerate()
        .map(|(rank, &i)| (connect_2[i].as_str(), rank))
        .collect();
    assert_eq!(pos1, pos2, "canonical positions are per-endpoint");

    // Sanity: the four endpoints rank distinctly (a rank collision would
    // make two peers indistinguishable to the ordering).
    let ranks = [a.as_str(), b.as_str(), c.as_str(), d.as_str()]
        .iter()
        .map(|e| endpoint_rank(&KEY, e))
        .collect::<HashSet<_>>();
    assert_eq!(ranks.len(), 4, "distinct endpoints rank distinctly");

    // Identity matters: replacing one endpoint changes the split — the
    // shares are pinned to the endpoint set, not to connect slots.
    let e = "192.0.2.10:20000".to_string(); // same host, different port
    let connect_3 = vec![a.clone(), b.clone(), c.clone(), e];
    let s3 = shares_for(&connect_3);
    assert_ne!(s1, s3, "one changed endpoint changes the split");
}
