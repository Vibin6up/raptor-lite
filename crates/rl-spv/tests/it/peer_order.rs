//! P4-A2-1 peer-slot selection (PLAN §5.3): the ordering of every live
//! phase — handshaken peers first (best score), then smartnodes (stored
//! SML), then the address book, then the embedded seeds — with the /16
//! diversity caps (≤8 outbound, ≤2 per /16, ≥4 /16s when available) and
//! the per-run shuffle of equal scores, with a seeded RNG (Fable F24's
//! peer half: the same seeds never always get the scan).
//!
//! Pure-function tests over [`rl_spv::peers::pick_slots`],
//! [`rl_spv::peers::settle_handshaken`] (driven through an in-memory
//! `PeerManager`) and [`rl_spv::peers::smartnode_endpoint`]: no
//! network, no sqlite store.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use rand::SeedableRng;
use rand::rngs::StdRng;

use rl_p2p::peer::address::InMemoryAddressStore;
use rl_p2p::peer::manager::{ManagerConfig, PeerManager, sixteen_key};
use rl_p2p::peer::transport::Endpoint;
use rl_primitives::special::SmlEntry;
use rl_spv::peers::{
    MIN_SIXTEENS, PeerSlot, PeerTier, pick_slots, settle_handshaken, smartnode_endpoint,
};

fn ep(host: &str, port: u16) -> Endpoint {
    Endpoint::new(host.to_owned(), port)
}

/// A seed-tier candidate on port 10226.
fn seed(host: &str, score: f64) -> PeerSlot {
    PeerSlot {
        endpoint: ep(host, 10226),
        tier: PeerTier::Seed,
        score,
    }
}

fn book(host: &str, score: f64) -> PeerSlot {
    PeerSlot {
        endpoint: ep(host, 10226),
        tier: PeerTier::Book,
        score,
    }
}

fn handshaken(host: &str, score: f64) -> PeerSlot {
    PeerSlot {
        endpoint: ep(host, 10226),
        tier: PeerTier::Handshaken,
        score,
    }
}

fn smartnode(host: &str) -> PeerSlot {
    PeerSlot {
        endpoint: ep(host, 10226),
        tier: PeerTier::Smartnode,
        score: 0.0,
    }
}

fn rng(seed: u64) -> StdRng {
    StdRng::seed_from_u64(seed)
}

fn cfg() -> ManagerConfig {
    ManagerConfig::default()
}

/// Distinct /16 count of a picked list.
fn nets(picked: &[Endpoint]) -> usize {
    let mut s = std::collections::BTreeSet::new();
    for e in picked {
        s.insert(sixteen_key(&e.host));
    }
    s.len()
}

fn hosts(picked: &[Endpoint]) -> Vec<String> {
    picked.iter().map(|e| e.host.clone()).collect()
}

#[test]
fn tiers_handshaken_smartnode_book_seed() {
    // 2 handshaken (best score first), 2 smartnodes, 3 book (two at 5.0,
    // one at 1.0), 4 seeds — 11 candidates on 11 distinct /16s; the cap
    // (8) cuts the last three seeds.
    let cands = vec![
        handshaken("10.1.0.1", 100.0),
        handshaken("10.2.0.1", 500.0),
        smartnode("10.3.0.1"),
        smartnode("10.4.0.1"),
        book("10.5.0.1", 5.0),
        book("10.6.0.1", 1.0),
        book("10.7.0.1", 5.0),
        seed("10.8.0.1", 0.0),
        seed("10.9.0.1", 0.0),
        seed("10.10.0.1", 0.0),
        seed("10.11.0.1", 0.0),
    ];
    let picked = pick_slots(&cands, &cfg(), &mut rng(1));
    let h = hosts(&picked);

    assert_eq!(h.len(), 8, "cap: 8 outbound slots");
    // Handshaken first, best score first.
    assert_eq!(h[0], "10.2.0.1");
    assert_eq!(h[1], "10.1.0.1");
    // P6-X107: then the tiers are mixed — smartnode, book, smartnode, seed
    // (a tie is shuffled; the set is fixed); the smartnodes are used up, so
    // the next places go to the book (both 5.0s before the 1.0) and a seed.
    for x in [&h[2], &h[4]] {
        assert!(x == "10.3.0.1" || x == "10.4.0.1", "smartnode: {x}");
    }
    for x in [&h[3], &h[6]] {
        assert!(x == "10.5.0.1" || x == "10.7.0.1", "book: {x}");
    }
    for x in [&h[5], &h[7]] {
        assert!(
            x.starts_with("10.8")
                || x.starts_with("10.9")
                || x.starts_with("10.10")
                || x.starts_with("10.11"),
            "seed: {x}"
        );
    }
}

#[test]
fn per_sixteen_cap_and_fill() {
    // Five seed peers on ONE /16 (192.168.x) plus three book peers on
    // distinct /16s: at most 2 of the big /16 may be picked.
    let cands = vec![
        seed("192.168.1.1", 0.0),
        seed("192.168.1.2", 0.0),
        seed("192.168.1.3", 0.0),
        seed("192.168.1.4", 0.0),
        seed("192.168.2.5", 0.0), // same /16 (192.168)
        book("10.1.1.1", 10.0),
        book("10.2.1.1", 9.0),
        book("10.3.1.1", 8.0),
    ];
    let picked = pick_slots(&cands, &cfg(), &mut rng(2));
    let h = hosts(&picked);
    let big = h.iter().filter(|x| x.starts_with("192.168")).count();
    assert_eq!(big, 2, "at most 2 per /16: {h:?}");
    // 2 of the big /16 + the 3 book peers; the remaining big-/16 seeds
    // leave slots empty rather than break the cap (A1-R F1).
    assert_eq!(h.len(), 5, "slots stay empty rather than break the cap");
    assert!(nets(&picked) >= 4, "diversity floor: {h:?}");
}

#[test]
fn saturated_sixteen_never_filled() {
    // Only one /16 in the pool: 2 max, the rest of the slots stay empty
    // (A1-R F1).
    let cands = vec![
        seed("172.20.1.1", 0.0),
        seed("172.20.1.2", 0.0),
        seed("172.20.1.3", 0.0),
    ];
    let picked = pick_slots(&cands, &cfg(), &mut rng(3));
    assert_eq!(hosts(&picked).len(), 2);
    assert_eq!(nets(&picked), 1);
}

#[test]
fn four_nets_secured_before_repeats() {
    // Four high-score peers on /16 A, one low-score peer each on B..E:
    // the repeats of A are deferred until 4 distinct /16s are in, then
    // fill.
    let cands = vec![
        seed("172.16.0.1", 100.0),
        seed("172.16.0.2", 90.0),
        seed("172.16.0.3", 80.0),
        seed("172.16.0.4", 70.0),
        seed("172.17.0.1", 0.0),
        seed("172.18.0.1", 0.0),
        seed("172.19.0.1", 0.0),
        seed("172.21.0.1", 0.0),
    ];
    let picked = pick_slots(&cands, &cfg(), &mut rng(4));
    let h = hosts(&picked);
    assert_eq!(h.len(), 6, "{h:?}");
    assert_eq!(h[0], "172.16.0.1", "best score first overall");
    assert_eq!(nets(&picked), 5, "all five /16s present: {h:?}");
    let a = h.iter().filter(|x| x.starts_with("172.16")).count();
    assert_eq!(a, 2, "/16 A capped at 2 after the floor: {h:?}");
}

#[test]
fn floor_only_when_available() {
    // Only TWO distinct /16s in the pool: the floor (4) cannot be met;
    // the list fills to the per-/16 caps instead (4 peers, not 8).
    let cands = vec![
        seed("10.0.1.1", 0.0),
        seed("10.0.1.2", 0.0),
        seed("10.0.1.3", 0.0),
        seed("10.1.1.1", 0.0),
        seed("10.1.1.2", 0.0),
        seed("10.1.1.3", 0.0),
    ];
    let picked = pick_slots(&cands, &cfg(), &mut rng(5));
    assert_eq!(hosts(&picked).len(), 4, "2 x 2 per /16");
    assert_eq!(nets(&picked), 2);
    assert_eq!(MIN_SIXTEENS, 4, "the floor constant itself");
}

#[test]
fn shuffle_is_seeded_and_deterministic() {
    // Eight seeds across four /16s (2 each): every seed is picked; the
    // within-tie order is the shuffle, so it is fixed per RNG seed and
    // differs across seeds.
    let cands = vec![
        seed("10.0.1.1", 0.0),
        seed("10.0.1.2", 0.0),
        seed("10.1.1.1", 0.0),
        seed("10.1.1.2", 0.0),
        seed("10.2.1.1", 0.0),
        seed("10.2.1.2", 0.0),
        seed("10.3.1.1", 0.0),
        seed("10.3.1.2", 0.0),
    ];
    let a = pick_slots(&cands, &cfg(), &mut rng(1));
    let b = pick_slots(&cands, &cfg(), &mut rng(1));
    assert_eq!(hosts(&a), hosts(&b), "same seed → same order");
    let c = pick_slots(&cands, &cfg(), &mut rng(2));
    assert_ne!(
        hosts(&a),
        hosts(&c),
        "different seeds → different tie order ({:?} vs {:?})",
        hosts(&a),
        hosts(&c)
    );
    // The shuffle is a permutation: nothing lost, nothing invented.
    let mut got = hosts(&a);
    got.sort();
    let mut want: Vec<String> = cands.iter().map(|s| s.endpoint.host.clone()).collect();
    want.sort();
    assert_eq!(got, want);
}

#[test]
fn score_beats_tie_order_within_tier() {
    // Book tier only: scores 5.0 / 5.0 / 1.0 — the 1.0 never precedes a
    // 5.0, whatever the shuffle does to the tie.
    let cands = vec![
        book("10.5.0.1", 5.0),
        book("10.6.0.1", 1.0),
        book("10.7.0.1", 5.0),
    ];
    for seed in 0..8u64 {
        let h = hosts(&pick_slots(&cands, &cfg(), &mut rng(seed)));
        let pos_10 = h.iter().position(|x| x == "10.6.0.1").unwrap_or(usize::MAX);
        let pos_5a = h.iter().position(|x| x == "10.5.0.1").unwrap_or(usize::MAX);
        let pos_5b = h.iter().position(|x| x == "10.7.0.1").unwrap_or(usize::MAX);
        assert!(pos_5a < pos_10 && pos_5b < pos_10, "seed {seed}: {h:?}");
    }
}

#[test]
fn handshaken_list_cumulative_across_passes() {
    // P4-A2-F1 (P4-A2-R1 F1): a peer that passes consecutive passes is
    // still listed after the second and after the third pass. The old
    // per-pass rebuild dropped it on its second pass — `mark_connected`
    // then returns `AlreadyConnected`, and only an `Ok` result was
    // added to the list. Distinct /16s so the 2-per-/16 cap never
    // interferes.
    let mut mgr = PeerManager::new(InMemoryAddressStore::new());
    let a = ep("10.0.0.1", 10226);
    let b = ep("10.1.0.1", 10226);
    let c = ep("10.2.0.1", 10226);

    // Pass 1: a and b answer their handshake.
    let list = settle_handshaken(
        &mut mgr,
        Vec::new(),
        &[(a.clone(), Some(100), 5), (b.clone(), Some(100), 6)],
        1_000,
    );
    assert_eq!(list.len(), 2, "pass 1 lists both: {list:?}");

    // Pass 2: the same two answer again (both already connected in the
    // manager's pool → `AlreadyConnected`). The regression: they must
    // stay listed.
    let list = settle_handshaken(
        &mut mgr,
        list,
        &[(a.clone(), Some(101), 5), (b.clone(), Some(101), 6)],
        2_000,
    );
    assert_eq!(list.len(), 2, "pass 2 keeps both: {list:?}");

    // Pass 3: a fails its handshake (dropped), b answers, c answers for
    // the first time.
    let list = settle_handshaken(
        &mut mgr,
        list,
        &[
            (a.clone(), None, 7),
            (b.clone(), Some(102), 5),
            (c.clone(), Some(102), 6),
        ],
        3_000,
    );
    let has = |host: &str| list.iter().any(|(e, _)| e.host == host);
    assert!(
        has("10.1.0.1") && has("10.2.0.1"),
        "pass 3 keeps b, adds c: {list:?}"
    );
    assert!(!has("10.0.0.1"), "a failed pass 3's handshake: {list:?}");

    // Pass 4: b alone answers; c was not tried and carries over.
    let list = settle_handshaken(&mut mgr, list, &[(b.clone(), Some(103), 5)], 4_000);
    assert_eq!(list.len(), 2, "pass 4 keeps the untried entry: {list:?}");
}

fn entry_v4(a: u8, b: u8, c: u8, d: u8, port: u16) -> SmlEntry {
    let mut net_addr = [0u8; 16];
    // Core src/netaddress.h:56 — ten zeros + FF FF + the four octets.
    net_addr[10] = 0xff;
    net_addr[11] = 0xff;
    net_addr[12] = a;
    net_addr[13] = b;
    net_addr[14] = c;
    net_addr[15] = d;
    SmlEntry {
        pro_reg_tx_hash: rl_primitives::hash::Hash256::ZERO,
        confirmed_hash: rl_primitives::hash::Hash256::ZERO,
        net_addr,
        port,
        operator_pub_key: [0u8; 48],
        key_id_voting: [0u8; 20],
        is_valid: true,
    }
}

#[test]
fn smartnode_endpoint_ipv4_mapped() {
    let e = entry_v4(24, 21, 130, 241, 10226);
    let ep = smartnode_endpoint(&e).expect("v4-mapped decodes");
    assert_eq!(ep.host, "24.21.130.241");
    assert_eq!(ep.port, 10226);
}

#[test]
fn smartnode_endpoint_ipv6_raw() {
    let mut e = entry_v4(0, 0, 0, 0, 10226);
    let mut net_addr = [0u8; 16];
    net_addr[15] = 1; // ::1
    e.net_addr = net_addr;
    let ep = smartnode_endpoint(&e).expect("raw v6 decodes");
    assert_eq!(ep.host, "::1");
}

#[test]
fn smartnode_endpoint_onion_and_internal_refused() {
    let mut e = entry_v4(0, 0, 0, 0, 10226);
    // TORv2-in-IPv6 prefix (src/netaddress.h:64).
    e.net_addr[..6].copy_from_slice(&[0xfd, 0x87, 0xd8, 0x7e, 0xeb, 0x43]);
    assert!(
        smartnode_endpoint(&e).is_none(),
        "TORv2 is not publicly routable"
    );
    // Internal prefix (src/netaddress.h:73).
    e.net_addr[..6].copy_from_slice(&[0xfd, 0x6b, 0x88, 0xc0, 0x87, 0x24]);
    assert!(
        smartnode_endpoint(&e).is_none(),
        "internal is not publicly routable"
    );
}
