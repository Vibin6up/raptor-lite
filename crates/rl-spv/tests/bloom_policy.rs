//! P3-A4-2 scan privacy policy (PLAN §5.8) — proptests.
//!
//! - partitions cover every real element exactly once;
//! - decoys never collide with real elements and are unique across shares;
//! - no two shares carry the same full element set;
//! - two loads never carry the same full set;
//! - `reload_due` boundaries (every 500 scanned blocks / on reconnect);
//! - purity: same seed → same partition;
//! - a load's filters wire their elements into BIP37 filters sized at the
//!   per-transaction 2 % budget (padded to the minimum design count + the
//!   derived per-element rate);
//! - the scan filters hold that budget against typical Raptoreum tx items
//!   and sit at design fill on load (P3-A4-8 — the per-element 2 % sizing
//!   delivered ~100 % of txs; sized-but-empty headroom starved it to ~0.04 %).

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::HashSet;

use proptest::prelude::*;
use rand::SeedableRng;
use rand::rngs::StdRng;
use rl_primitives::tx::OutPoint;
use rl_primitives::{Hash160, Hash256};
use rl_spv::bloom::BLOOM_UPDATE_NONE;
use rl_spv::bloom::BloomFilter;
use rl_spv::bloom::policy::{
    DEFAULT_FP_RATE, MIN_SCAN_FILTER_ELEMENTS, MIN_SCAN_PEERS, PolicyError, RELOAD_EVERY_BLOCKS,
    ScanLoad, TYPICAL_ITEMS_PER_TX, WatchSet, load, partition, per_element_fp_rate, reload_due,
};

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
        let shares = partition(&set, &peers, &mut seeded(seed)).unwrap();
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
        let shares = partition(&set, &peers, &mut seeded(seed)).unwrap();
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
        let shares = partition(&set, &peers, &mut seeded(seed)).unwrap();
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
        let a = load(&set, &peers, &mut seeded(seed)).unwrap();
        let b = load(&set, &peers, &mut seeded(seed.wrapping_add(1))).unwrap();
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
        partition(&set, &none, &mut seeded(7)),
        Err(PolicyError::TooFewPeers { .. })
    ));
    assert_eq!(
        partition(&set, &[0], &mut seeded(7)),
        Err(PolicyError::TooFewPeers {
            have: 1,
            min: MIN_SCAN_PEERS
        })
    );
}

#[test]
fn empty_watchset_produces_no_shares() {
    let set = WatchSet::default();
    let shares = partition(&set, &[0usize, 1, 2], &mut seeded(1)).unwrap();
    assert!(shares.is_empty());
    let load = load(&set, &[0usize, 1, 2], &mut seeded(1)).unwrap();
    assert!(load.shares.is_empty());
}

#[test]
fn same_seed_gives_same_partition() {
    let set = fixed_set();
    let peers = vec![0usize, 1];
    let a = partition(&set, &peers, &mut seeded(42)).unwrap();
    let b = partition(&set, &peers, &mut seeded(42)).unwrap();
    assert_eq!(a, b);
}

#[test]
fn scan_load_filters_wire_elements_at_scan_sizing() {
    assert_eq!(DEFAULT_FP_RATE, 0.02);
    let set = fixed_set();
    let load = load(&set, &[0usize, 1], &mut seeded(42)).unwrap();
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
    let load = load(&set, &peers, &mut seeded(7)).unwrap();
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
    let load = load(&set, &peers, &mut seeded(7)).unwrap();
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
    let load = load(&set, &peers, &mut seeded(7)).unwrap();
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
