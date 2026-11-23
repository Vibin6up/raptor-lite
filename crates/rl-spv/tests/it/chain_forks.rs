//! `HeaderChain` fork behaviour (proptest random forks), the ChainLock `pin`
//! primitive ("never reorg below a pinned block", PLAN §5.4) exercised without
//! real CLs, the nMinimumChainWork floor as a typed error, out-of-order
//! arrival, and a random-corruption proptest for stored link bytes.

use std::fs;
use std::path::Path;

use proptest::prelude::*;
use rl_primitives::Hash256;
use rl_primitives::block::{BlockHash, BlockHeader};
use rl_primitives::encoding::{Decodable, Decoder};
use rl_spv::chain::{ChainError, HeaderChain, block_work};
use rl_spv::store::checkpoints::MAINNET;
use rl_spv::store::{Store, U256};

const BITS: u32 = 0x2000_1fff; // per-block work 0x800 = 2048

fn synth(prev: BlockHash, nonce: u64) -> BlockHeader {
    // `prev` carries the parent hash in wire (internal) byte order — the
    // same bytes `hash()` stores (P2-BO-2); nothing is normalized.
    BlockHeader {
        version: 4,
        prev_block: prev,
        merkle_root: Hash256::of(&nonce.to_le_bytes()),
        time: 1_700_000_000,
        bits: BITS,
        nonce: (nonce % 0x100_000_000) as u32,
    }
}

fn build_branch(
    chain: &mut HeaderChain,
    from: BlockHash,
    n: usize,
    seed: u64,
) -> Result<(Vec<BlockHash>, BlockHash), ChainError> {
    let mut hashes = Vec::with_capacity(n);
    let mut cur = from;
    for i in 0..n {
        let h = synth(cur, seed.wrapping_mul(1_000_003).wrapping_add(i as u64));
        chain.connect(&h)?;
        hashes.push(h.hash());
        cur = h.hash();
    }
    Ok((hashes, cur))
}

/// Deterministic twin of the proptest: the strictly longer branch wins.
#[test]
fn fork_choice_picks_most_work_branch() {
    assert_eq!(block_work(BITS), U256::from(0x800), "per-block work oracle");
    let mut chain = HeaderChain::new();
    let cp = MAINNET[0]; // 5145 anchor
    chain.seed_checkpoint(cp).expect("seed 5145");

    let (_, tip_a) = build_branch(&mut chain, cp.hash, 2, 7).expect("branch A");
    let (_, tip_b) = build_branch(&mut chain, cp.hash, 5, 9).expect("branch B");
    assert_eq!(chain.best_hash(), Some(tip_b), "longer branch wins");
    chain.verify(tip_a).expect("branch A anchored");
    chain.verify(tip_b).expect("branch B anchored");
    assert_eq!(chain.best_chain().first().copied(), Some(tip_b));
}

proptest::proptest! {
#[test]
fn random_forks_most_work_wins(
    len_a in 1usize..=10,
    len_b in 1usize..=10,
    seed in any::<u64>(),
) {
    let mut chain = HeaderChain::new();
    let cp = MAINNET[0];
    chain.seed_checkpoint(cp).expect("seed");
    let (_, tip_a) = build_branch(&mut chain, cp.hash, len_a, seed).expect("A");
    let (_, tip_b) = build_branch(&mut chain, cp.hash, len_b, seed.wrapping_add(1)).expect("B");

    // Equal per-block work ⇒ more blocks = more work; ties keep the
    // first-connected tip (A is connected first).
    let want = if len_a >= len_b { tip_a } else { tip_b };
    prop_assert_eq!(chain.best_hash(), Some(want));
    chain.verify(tip_a).expect("A anchored");
    chain.verify(tip_b).expect("B anchored");
    prop_assert_eq!(chain.best_chain().first().copied(), Some(want));
}
}

/// PLAN §5.4: pinning a block makes the fork choice refuse to orphan it.
#[test]
fn pin_refuses_reorg_below_it() {
    let mut chain = HeaderChain::new();
    let cp = MAINNET[0];
    chain.seed_checkpoint(cp).expect("seed");

    let (_, tip_a) = build_branch(&mut chain, cp.hash, 4, 7).expect("branch A");
    chain.pin(tip_a).expect("pin tip A");
    assert!(chain.is_pinned(tip_a));
    assert!(matches!(
        chain.pin(Hash256::of(b"unknown")),
        Err(ChainError::UnknownNode { .. })
    ));

    // Branch B up to parity with A: equal work → no switch, pin untouched.
    let mut b = cp.hash;
    for i in 0..4 {
        let h = synth(b, 1_000 + i);
        chain.connect(&h).expect("connect B (parity)");
        b = h.hash();
    }
    assert_eq!(chain.best_hash(), Some(tip_a), "tie keeps A");

    // One block past parity: B strictly more work → must be refused.
    let h = synth(b, 2_000);
    match chain.connect(&h) {
        Err(ChainError::ReorgBelowPin { pin, new_tip }) => {
            assert_eq!(pin, tip_a);
            assert_eq!(new_tip, h.hash());
        }
        other => panic!("expected ReorgBelowPin, got {other:?}"),
    }
    assert_eq!(chain.best_hash(), Some(tip_a), "best unchanged");

    // Extending the pinned branch stays allowed and takes best.
    let h2 = synth(tip_a, 3_000);
    chain.connect(&h2).expect("extend A");
    assert_eq!(chain.best_hash(), Some(h2.hash()));
}

proptest::proptest! {
#[test]
fn pin_never_orphaned(
    pinned_at in 1usize..=5,
    ext in 1usize..=5,
    seed in any::<u64>(),
) {
    let mut chain = HeaderChain::new();
    let cp = MAINNET[0];
    chain.seed_checkpoint(cp).expect("seed");
    let (a, _) = build_branch(&mut chain, cp.hash, pinned_at, seed).expect("branch A");
    let pin = a[pinned_at - 1];
    chain.pin(pin).expect("pin");

    let mut b = cp.hash;
    let mut refused = false;
    for i in 0..(pinned_at + ext) {
        let h = synth(b, seed.wrapping_add(1).wrapping_mul(1_000) + i as u64);
        match chain.connect(&h) {
            Ok(_) => {}
            Err(ChainError::ReorgBelowPin { .. }) => refused = true,
            Err(e) => panic!("unexpected error: {e}"),
        }
        b = h.hash();
        let best = chain.best_hash().expect("best exists");
        prop_assert!(chain.is_ancestor(pin, best), "best left the pinned branch");
    }
    // B is strictly longer than A ⇒ at some point a switch was refused.
    prop_assert!(refused);
}
}

/// Out-of-order arrival: a grandchild may arrive before its parent; it stays
/// unlinked (typed `NotAnchored` on verify) until the missing parent lands,
/// then the branch anchors retroactively.
#[test]
fn out_of_order_arrival_anchors_later() {
    let mut chain = HeaderChain::new();
    let cp = MAINNET[0];
    chain.seed_checkpoint(cp).expect("seed");

    let h1 = synth(cp.hash, 11);
    let h2 = synth(h1.hash(), 12);
    chain.connect(&h2).expect("connect grandchild first");
    assert!(chain.node(h2.hash()).unwrap().height.is_none(), "unlinked");
    assert!(matches!(
        chain.verify(h2.hash()),
        Err(ChainError::NotAnchored { .. })
    ));

    chain.connect(&h1).expect("connect parent");
    assert_eq!(chain.node(h2.hash()).unwrap().height, Some(5147));
    chain.verify(h2.hash()).expect("anchored now");
}

/// The nMinimumChainWork floor is enforced as a typed error at both the
/// seed path and the connect path — never a panic.
#[test]
fn work_floor_is_typed_error() {
    // Seed path: anchor exactly at the floor height with too little work.
    let mut c = HeaderChain::with_minimum(10, U256::from(10_000));
    let h = synth(BlockHash::ZERO, 1);
    let err = c
        .seed_anchor(10, h.hash(), U256::from(9_999))
        .expect_err("floor");
    assert!(matches!(
        err,
        ChainError::BelowMinimumChainWork { height: 10, .. }
    ));

    // Connect path: cumulative work below the floor at the floor height.
    let child = synth(h.hash(), 2); // 36_000 + 2_048 = 38_048 < 40_000
    let mut c4 = HeaderChain::with_minimum(10, U256::from(40_000));
    c4.seed_anchor(9, h.hash(), U256::from(36_000))
        .expect("anchor");
    let err = c4.connect(&child).expect_err("floor on connect");
    assert!(matches!(
        err,
        ChainError::BelowMinimumChainWork { height: 10, .. }
    ));
    // The node is still recorded (unlinked), so later context can reuse it.
    assert!(c4.node(child.hash()).is_some());
}

// --- P6-G06 (finding 048): the chain itself enforces checkpoints and the
// work floor, whatever order the headers arrive in. ---

const W_A: u64 = 100_000; // cumulative work seeded at checkpoint A
const PER_BLOCK: u64 = 0x800; // block_work(BITS)

/// `n` linked headers above `from` (not connected).
fn synth_branch(from: BlockHash, n: usize, seed: u64) -> Vec<BlockHeader> {
    let mut out = Vec::with_capacity(n);
    let mut cur = from;
    for i in 0..n {
        let h = synth(cur, seed.wrapping_mul(1_000_003).wrapping_add(i as u64));
        cur = h.hash();
        out.push(h);
    }
    out
}

/// No work floor (regtest-like); checkpoints A at 10 and B at 20, where B
/// is the header at 20 of the returned real branch (heights 11..=20).
type CheckpointFixture = (HeaderChain, BlockHash, Vec<BlockHeader>);

fn two_checkpoints() -> Result<CheckpointFixture, ChainError> {
    let mut chain = HeaderChain::with_minimum(0, U256::ZERO);
    let a = Hash256::of(b"checkpoint A");
    chain.seed_anchor(10, a, U256::from(W_A))?;
    let real = synth_branch(a, 10, 1);
    let b = real[9].hash();
    chain.seed_anchor(20, b, U256::from(W_A + 10 * PER_BLOCK))?;
    Ok((chain, a, real))
}

#[test]
fn branch_conflicting_with_checkpoint_refused_parent_first() {
    let (mut chain, a, real) = two_checkpoints().expect("fixture");
    let b = real[9].hash();
    for h in &real {
        chain.connect(h).expect("real branch");
    }
    assert_eq!(chain.best_hash(), Some(b));

    // A longer branch from A whose header at height 20 is not B.
    let fake = synth_branch(a, 12, 2);
    for h in &fake[..9] {
        chain.connect(h).expect("fake below B's height");
    }
    let err = chain.connect(&fake[9]).expect_err("header at 20 is not B");
    assert_eq!(
        err,
        ChainError::ConflictsWithCheckpoint {
            height: 20,
            hash: fake[9].hash(),
            checkpoint: b,
        }
    );
    for h in &fake[10..] {
        chain.connect(h).expect("descendants stay unlinked");
    }
    assert!(chain.node(fake[9].hash()).unwrap().height.is_none());
    assert!(chain.node(fake[11].hash()).unwrap().height.is_none());
    assert_eq!(chain.best_hash(), Some(b), "best tip unchanged");
}

#[test]
fn branch_conflicting_with_checkpoint_refused_child_first() {
    let (mut chain, a, real) = two_checkpoints().expect("fixture");
    let b = real[9].hash();
    for h in &real {
        chain.connect(h).expect("real branch");
    }
    let fake = synth_branch(a, 12, 2);
    for h in fake[1..].iter().rev() {
        chain.connect(h).expect("unlinked until the root arrives");
    }
    let err = chain
        .connect(&fake[0])
        .expect_err("anchoring reaches 20 ≠ B");
    assert_eq!(
        err,
        ChainError::ConflictsWithCheckpoint {
            height: 20,
            hash: fake[9].hash(),
            checkpoint: b,
        }
    );
    assert_eq!(chain.node(fake[8].hash()).unwrap().height, Some(19));
    assert!(chain.node(fake[9].hash()).unwrap().height.is_none());
    assert!(chain.node(fake[11].hash()).unwrap().height.is_none());
    assert_eq!(chain.best_hash(), Some(b), "best tip unchanged");
}

#[test]
fn real_branch_through_checkpoints_child_first_anchors() {
    let (mut chain, _a, real) = two_checkpoints().expect("fixture");
    let b = real[9].hash();
    for h in real.iter().rev() {
        chain.connect(h).expect("child-first real branch");
    }
    for (i, h) in real.iter().enumerate() {
        assert_eq!(chain.node(h.hash()).unwrap().height, Some(11 + i as u64));
    }
    assert_eq!(chain.best_hash(), Some(b));
    chain.verify(real[4].hash()).expect("anchored");
    let next = synth(b, 99);
    chain.connect(&next).expect("extend past B");
    assert_eq!(chain.best_hash(), Some(next.hash()));
}

/// Floor at height 15 just above what any branch from A carries there.
type FloorFixture = (HeaderChain, BlockHash, BlockHash, U256);

fn floor_chain() -> Result<FloorFixture, ChainError> {
    let min = U256::from(W_A + 5 * PER_BLOCK + 1);
    let mut chain = HeaderChain::with_minimum(15, min);
    let a = Hash256::of(b"checkpoint A");
    chain.seed_anchor(10, a, U256::from(W_A))?;
    let g = synth_branch(a, 4, 3); // heights 11..=14, under the floor height
    for h in &g {
        chain.connect(h)?;
    }
    Ok((chain, a, g[3].hash(), min))
}

#[test]
fn work_floor_same_answer_in_any_arrival_order() {
    let want = |min| ChainError::BelowMinimumChainWork {
        height: 15,
        have: U256::from(W_A + 5 * PER_BLOCK),
        minimum: min,
    };

    // Parent-first.
    let (mut chain, a, best, min) = floor_chain().expect("fixture");
    let f = synth_branch(a, 7, 4); // heights 11..=17
    for h in &f[..4] {
        chain.connect(h).expect("under the floor height");
    }
    let e1 = chain.connect(&f[4]).expect_err("floor parent-first");
    for h in &f[5..] {
        chain.connect(h).expect("descendants stay unlinked");
    }
    assert_eq!(e1, want(min));
    assert!(chain.node(f[6].hash()).unwrap().height.is_none());
    assert_eq!(chain.best_hash(), Some(best), "best tip unchanged");

    // Child-first.
    let (mut chain, _, best, min) = floor_chain().expect("fixture");
    for h in f[1..].iter().rev() {
        chain.connect(h).expect("unlinked until the root arrives");
    }
    let e2 = chain.connect(&f[0]).expect_err("floor child-first");
    assert_eq!(e2, want(min));
    assert_eq!(e1, e2);
    assert_eq!(chain.node(f[3].hash()).unwrap().height, Some(14));
    assert!(chain.node(f[4].hash()).unwrap().height.is_none());
    assert!(chain.node(f[6].hash()).unwrap().height.is_none());
    assert_eq!(chain.best_hash(), Some(best), "best tip unchanged");
}

fn tiny_store_dir(name: &str) -> std::path::PathBuf {
    // Unique per case: proptest cases run concurrently and must never share
    // a store directory (one case's cold-open would wipe another's file).
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let d = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/p2a2-tests")
        .join(format!(
            "{name}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
    let _ = fs::remove_dir_all(&d);
    d
}

fn first_headers(n: usize) -> Result<Vec<BlockHeader>, String> {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-vectors/headers/genesis_2100.json");
    let text = fs::read_to_string(&path).map_err(|e| format!("read vectors: {e}"))?;
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("parse vectors: {e}"))?;
    let hs = v["headers"]
        .as_array()
        .ok_or_else(|| "headers array".to_string())?;
    hs.iter()
        .take(n)
        .map(|e| {
            let hex = e["header"]
                .as_str()
                .ok_or_else(|| "raw header hex".to_string())?;
            let mut raw = [0u8; 80];
            for k in 0..80 {
                raw[k] = u8::from_str_radix(&hex[2 * k..2 * k + 2], 16)
                    .map_err(|e| format!("hex byte: {e}"))?;
            }
            BlockHeader::decode(&mut Decoder::new(&raw)).map_err(|e| format!("decode: {e}"))
        })
        .collect()
}

proptest::proptest! {
#[test]
fn corrupted_link_byte_random_rejected(
    rec in 1usize..=2,
    off in 0usize..32,
    byte in any::<u8>(),
) {
    let dir = tiny_store_dir("proptest-corrupt");
    let hs = first_headers(3).expect("vectors");
    let mut store = Store::open_cold(&dir, 0).expect("cold");
    for h in &hs {
        store.append(h).expect("append");
    }
    store.close().expect("close");

    let path = dir.join("headers.dat");
    let mut buf = fs::read(&path).expect("read");
    let pos = rec * 80 + 4 + off; // inside the record's prev_block field
    let orig = buf[pos];
    buf[pos] = byte;
    fs::write(&path, buf).expect("corrupt");

    let mut s2 = Store::open(&dir).expect("reopen");
    if byte == orig {
        assert_eq!(s2.dat.len(), 3, "unchanged byte: nothing dropped");
        s2.check_links().expect("unchanged byte: ok");
    } else {
        // P6-H1: a record whose link cannot validate is torn garbage — the
        // open-time walk drops it with everything above it, the surviving
        // prefix stays consistent, and the driver re-fetches what was
        // dropped. The pre-fix expectation (a hard BrokenLink here) is
        // gone by design: that state bricked a killed first sync.
        assert_eq!(s2.dat.len(), rec as u64, "the corrupt record is dropped");
        assert_eq!(s2.dat.tip_height(), Some((rec - 1) as u64));
        s2.check_links().expect("surviving prefix is consistent");
        // Resync from the kept tip: the good header re-links.
        assert_eq!(s2.append(&hs[rec]).expect("re-append after repair"), rec as u64);
    }
    s2.close().expect("close");
}
}

// --- P4-A4-2 (Fable F18): work-majority fork following --------------------

use rl_primitives::network::Chain;
use rl_spv::live::{ForkVerdict, ForkVote, PeerForkVote, fold_fork_votes};

/// A `Fork(h)` vote from a peer on `subnet` announcing tip `peer_height`.
fn fork_vote(h: u64, subnet: u64, peer_height: u64) -> ForkVote {
    ForkVote {
        vote: PeerForkVote::Fork(h),
        subnet,
        peer_height,
    }
}

/// An `Extends` vote (the peer is still on our chain).
fn extends(subnet: u64, peer_height: u64) -> ForkVote {
    ForkVote {
        vote: PeerForkVote::Extends,
        subnet,
        peer_height,
    }
}

/// F18: one stale or hostile peer no longer vetoes recovery. Two peers in
/// different /16s serve the fork at 100; a stale peer still on our chain
/// (Extends) and a hostile peer voting a less-work fork (90, lower
/// announced tip) cannot veto on their own.
#[test]
fn one_dissenting_peer_no_longer_vetoes() {
    let v = fold_fork_votes(
        &[
            fork_vote(100, 0x0a00, 5_000),
            fork_vote(100, 0x1400, 5_001),
            extends(0x1e00, 4_900),
            fork_vote(90, 0x2800, 4_950),
        ],
        None,
        Chain::Mainnet,
    );
    assert_eq!(v, ForkVerdict::Follow(100), "{v:?}");

    // The most-work fork wins even against a bigger serving set: here the
    // 90-fork's peer announces the HIGHER tip, so it is the most-work fork
    // — and one serving peer fails ITS quorum.
    let v = fold_fork_votes(
        &[
            fork_vote(100, 0x0a00, 5_000),
            fork_vote(100, 0x1400, 5_001),
            fork_vote(90, 0x2800, 6_000),
        ],
        None,
        Chain::Mainnet,
    );
    assert!(
        matches!(v, ForkVerdict::Refused(_)),
        "hostile most-work fork alone must not be followed: {v:?}"
    );
}

/// Two peers in ONE /16 are one /16 on mainnet (quorum unmet); the same
/// pair follows on regtest, where the /16 distinction is off (a local
/// harness is one /16, as `relay_networks`).
#[test]
fn two_peers_one_subnet_need_the_chain_exception() {
    let v = fold_fork_votes(
        &[fork_vote(100, 0x0a00, 5_000), fork_vote(100, 0x0a00, 5_001)],
        None,
        Chain::Mainnet,
    );
    assert!(
        matches!(v, ForkVerdict::Refused(_)),
        "same /16 twice is one /16: {v:?}"
    );
    assert_eq!(
        fold_fork_votes(
            &[fork_vote(100, 0x7f00, 5_000), fork_vote(100, 0x7f00, 5_001)],
            None,
            Chain::Regtest,
        ),
        ForkVerdict::Follow(100),
        "regtest: two peers suffice"
    );
}

/// Nothing below a ChainLock ever reorgs: a quorate fork below the stored
/// ChainLock height is refused; at the ChainLock height it is allowed.
#[test]
fn fork_below_chainlock_never_followed() {
    let v = fold_fork_votes(
        &[fork_vote(90, 0x0a00, 5_000), fork_vote(90, 0x1400, 5_001)],
        Some(100),
        Chain::Mainnet,
    );
    assert!(matches!(v, ForkVerdict::Refused(_)), "{v:?}");
    assert_eq!(
        fold_fork_votes(
            &[fork_vote(100, 0x0a00, 5_000), fork_vote(100, 0x1400, 5_001)],
            Some(100),
            Chain::Mainnet,
        ),
        ForkVerdict::Follow(100),
        "a fork AT the ChainLock height is allowed"
    );
}

/// With two distinct quorate forks, the most-work one (highest announced
/// tip among its serving peers) is followed; a tie on work keeps the
/// higher fork point (it orphans less of our chain).
#[test]
fn most_work_fork_wins() {
    let v = fold_fork_votes(
        &[
            fork_vote(100, 0x0a00, 5_000),
            fork_vote(100, 0x1400, 5_001),
            fork_vote(200, 0x1e00, 6_000),
            fork_vote(200, 0x2800, 6_001),
        ],
        None,
        Chain::Mainnet,
    );
    assert_eq!(v, ForkVerdict::Follow(200), "{v:?}");
    let v = fold_fork_votes(
        &[
            fork_vote(100, 0x0a00, 5_000),
            fork_vote(100, 0x1400, 5_000),
            fork_vote(200, 0x1e00, 5_000),
            fork_vote(200, 0x2800, 5_000),
        ],
        None,
        Chain::Mainnet,
    );
    assert_eq!(
        v,
        ForkVerdict::Follow(200),
        "work tie keeps the higher fork point: {v:?}"
    );
}

/// A lone fork vote (one serving peer, the rest unknown) fails the quorum.
#[test]
fn lone_fork_vote_refused() {
    let v = fold_fork_votes(
        &[
            fork_vote(5, 0x0a00, 50),
            ForkVote {
                vote: PeerForkVote::Unknown,
                subnet: 0x1400,
                peer_height: 0,
            },
        ],
        None,
        Chain::Mainnet,
    );
    assert!(matches!(v, ForkVerdict::Refused(_)), "{v:?}");
    // No fork reported at all — none.
    assert_eq!(
        fold_fork_votes(
            &[extends(0x0a00, 50), extends(0x1400, 50)],
            None,
            Chain::Mainnet
        ),
        ForkVerdict::None
    );
}
