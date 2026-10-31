//! P3-A4-2 scan privacy policy (PLAN §5.8) — proptests.
//!
//! - partitions cover every real element exactly once;
//! - decoys never collide with real elements and are unique across shares;
//! - no two shares carry the same full element set;
//! - two loads never carry the same full set;
//! - `reload_due` boundaries (every 500 scanned blocks / on reconnect);
//! - purity: same seed → same partition;
//! - a share's filter wires its elements into a BIP37 filter at the 2 % fp
//!   rate with the load's tweak.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::HashSet;

use proptest::prelude::*;
use rand::SeedableRng;
use rand::rngs::StdRng;
use rl_primitives::tx::OutPoint;
use rl_primitives::{Hash160, Hash256};
use rl_spv::bloom::BLOOM_UPDATE_NONE;
use rl_spv::bloom::policy::{
    DEFAULT_FP_RATE, MIN_SCAN_PEERS, PolicyError, RELOAD_EVERY_BLOCKS, ScanLoad, WatchSet, load,
    partition, reload_due,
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
fn share_filter_wires_elements_at_default_fp_rate() {
    assert_eq!(DEFAULT_FP_RATE, 0.02);
    let set = fixed_set();
    let load = load(&set, &[0usize, 1], &mut seeded(42)).unwrap();
    for share in &load.shares {
        let f = share.filter_default(load.n_tweak);
        assert_eq!(f.n_tweak(), load.n_tweak);
        assert_eq!(f.flags(), BLOOM_UPDATE_NONE);
        assert!(f.within_size_constraints());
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
