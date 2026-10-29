//! P2-A1-2 acceptance tests: PeerManager (/16 diversity, scoring, bans,
//! stall detection) and the in-memory AddressStore round-trip (PLAN §5.3,
//! §3.14). The sqlite AddressStore and its restart-persistence test are
//! P2-A5-1's.

use rl_p2p::peer::address::{AddressStore, InMemoryAddressStore, PeerRecord};
use rl_p2p::peer::manager::{BadData, CandidateSource, ManagerConfig, PeerManager, RangeId, Score};
use rl_p2p::peer::seeds::SeedEntry;
use rl_p2p::peer::transport::Endpoint;

/// `Result::expect` / `Option::unwrap` stand-ins — both methods are denied
/// workspace-wide (PLAN §9.6), and the explicit deny outranks clippy.toml's
/// test allowance, so tests panic through these helpers instead.
fn expect_ok<T, E: std::fmt::Debug>(r: Result<T, E>, what: &str) -> T {
    match r {
        Ok(v) => v,
        Err(e) => panic!("{what}: {e:?}"),
    }
}

fn expect_some<T>(o: Option<T>, what: &str) -> T {
    match o {
        Some(v) => v,
        None => panic!("{what}: was None"),
    }
}

const NOW: u32 = 1_700_000_000;

fn ep(host: &str) -> Endpoint {
    expect_ok(Endpoint::parse(host), "endpoint parses")
}

fn fresh() -> PeerManager<InMemoryAddressStore> {
    PeerManager::new(InMemoryAddressStore::new())
}

// ---------------------------------------------------------------- fills

#[test]
fn fill_rejects_third_peer_into_a_sixteen_when_other_networks_available() {
    let mut m = fresh();
    for h in ["10.0.1.1:10226", "10.0.1.2:10226", "10.0.1.3:10226"] {
        m.add_candidate(&ep(h), CandidateSource::Dns);
    }
    m.add_candidate(&ep("192.0.2.7:10226"), CandidateSource::Dns);

    let plan = m.plan_fill(NOW);
    assert_eq!(
        plan.chosen,
        vec![
            ep("10.0.1.1:10226"),
            ep("10.0.1.2:10226"),
            ep("192.0.2.7:10226")
        ]
    );
    assert_eq!(
        plan.rejected,
        vec![(
            ep("10.0.1.3:10226"),
            rl_p2p::peer::manager::RejectReason::SixteenCap
        )]
    );
    assert!(plan.diversity_ok, "two distinct /16s present");
}

#[test]
fn fill_never_fills_slots_with_one_sixteen_only() {
    // Whole pool is one /16: slots stay empty rather than break the
    // diversity rule (enforced, not aspirational).
    let mut m = fresh();
    for h in [
        "10.1.0.1:10226",
        "10.1.0.2:10226",
        "10.1.0.3:10226",
        "10.1.0.4:10226",
    ] {
        m.add_candidate(&ep(h), CandidateSource::Dns);
    }
    let plan = m.plan_fill(NOW);
    assert_eq!(
        plan.chosen,
        vec![ep("10.1.0.1:10226"), ep("10.1.0.2:10226")]
    );
    assert_eq!(
        plan.rejected.len(),
        2,
        "the 3rd and 4th into the same /16 are rejected"
    );
    assert!(
        plan.rejected
            .iter()
            .all(|(_, r)| matches!(r, rl_p2p::peer::manager::RejectReason::SixteenCap)),
        "rejection reason is SixteenCap, got {:?}",
        plan.rejected
    );
    assert!(!plan.diversity_ok, "only one /16 exists in the pool");
}

#[test]
fn fill_never_relaxes_the_sixteen_cap_when_no_other_network_remains() {
    // A1-R F1 regression: a pool of two /16s (2 x 10.1.0.x + 6 x 10.9.0.x,
    // all Dns, 8 slots). The old code admitted all 6 into 10.9 once no
    // candidate in another /16 was left. Now the cap is hard: 2 per /16,
    // the rest rejected with SixteenCap, slots stay empty.
    let mut m = fresh();
    for h in ["10.1.0.1:10226", "10.1.0.2:10226"] {
        m.add_candidate(&ep(h), CandidateSource::Dns);
    }
    for i in 1..=6 {
        m.add_candidate(&ep(&format!("10.9.0.{i}:10226")), CandidateSource::Dns);
    }

    let plan = m.plan_fill(NOW);
    let c10_1 = plan
        .chosen
        .iter()
        .filter(|e| e.host.starts_with("10.1."))
        .count();
    let c10_9 = plan
        .chosen
        .iter()
        .filter(|e| e.host.starts_with("10.9."))
        .count();
    assert_eq!(c10_1, 2);
    assert_eq!(
        c10_9, 2,
        "no 3rd+ peer into 10.9 even though no other /16 remains in the pool"
    );
    assert_eq!(
        plan.chosen.len(),
        4,
        "slots stay empty rather than break the cap"
    );
    assert_eq!(plan.rejected.len(), 4);
    assert!(
        plan.rejected
            .iter()
            .all(|(_, r)| matches!(r, rl_p2p::peer::manager::RejectReason::SixteenCap)),
        "every overflow rejection is SixteenCap, got {:?}",
        plan.rejected
    );
    assert!(plan.diversity_ok, "two distinct /16s are present");
}

#[test]
fn fill_priority_order_is_cached_then_smartnode_then_seed_then_dns_then_gossip() {
    let mut m = fresh();
    m.add_candidate(&ep("9.9.9.9:10226"), CandidateSource::Cached);
    m.set_smartnodes(&[ep("8.8.8.8:10226")]);
    m.load_seeds(&[SeedEntry {
        host: "7.7.7.7".into(),
        port: 10226,
    }]);
    m.add_candidate(&ep("6.6.6.6:10226"), CandidateSource::Dns);
    m.add_candidate(&ep("5.5.5.5:10226"), CandidateSource::Gossip);

    let plan = m.plan_fill(NOW);
    assert_eq!(
        plan.chosen,
        vec![
            ep("9.9.9.9:10226"),
            ep("8.8.8.8:10226"),
            ep("7.7.7.7:10226"),
            ep("6.6.6.6:10226"),
            ep("5.5.5.5:10226"),
        ]
    );
    assert!(plan.rejected.is_empty());
}

#[test]
fn fill_skips_banned_candidates() {
    let mut m = fresh();
    expect_ok(
        m.ban(&ep("10.9.0.1:10226"), BadData::BadSignature, NOW),
        "ban ok",
    );
    m.add_candidate(&ep("10.9.0.1:10226"), CandidateSource::Gossip);
    m.add_candidate(&ep("10.9.0.2:10226"), CandidateSource::Gossip);
    m.add_candidate(&ep("172.20.0.5:10226"), CandidateSource::Gossip);

    let plan = m.plan_fill(NOW);
    assert_eq!(
        plan.chosen,
        vec![ep("10.9.0.2:10226"), ep("172.20.0.5:10226")]
    );
    assert_eq!(
        plan.rejected,
        vec![(
            ep("10.9.0.1:10226"),
            rl_p2p::peer::manager::RejectReason::Banned(NOW + 86_400)
        )]
    );
    assert!(plan.diversity_ok);
}

#[test]
fn mark_connected_enforces_slots_sixteen_cap_and_bans() {
    let mut m = fresh();
    expect_ok(
        m.mark_connected(&ep("10.2.0.1:10226"), 10, NOW),
        "first slot ok",
    );
    expect_ok(
        m.mark_connected(&ep("10.2.0.2:10226"), 10, NOW),
        "second in /16 ok (cap is 2)",
    );
    // Third into the same /16: rejected (diversity would be 1, nothing else
    // in the pool).
    assert!(matches!(
        m.mark_connected(&ep("10.2.0.3:10226"), 10, NOW),
        Err(rl_p2p::peer::manager::ManagerError::SixteenCap(_))
    ));
    // A different /16 is fine.
    expect_ok(
        m.mark_connected(&ep("172.16.0.1:10226"), 10, NOW),
        "other /16 ok",
    );
    assert_eq!(m.free_slots(), 5, "3 of 8 slots in use");

    // Slot cap: config with 2 slots.
    let mut m2 = PeerManager::with_config(
        InMemoryAddressStore::new(),
        ManagerConfig {
            outbound_slots: 2,
            ..ManagerConfig::default()
        },
    );
    expect_ok(m2.mark_connected(&ep("10.9.0.1:10226"), 10, NOW), "slot 1");
    expect_ok(m2.mark_connected(&ep("10.9.0.2:10226"), 10, NOW), "slot 2");
    assert!(matches!(
        m2.mark_connected(&ep("172.16.0.2:10226"), 10, NOW),
        Err(rl_p2p::peer::manager::ManagerError::SlotsFull { slots: 2, cap: 2 })
    ));

    // Banned endpoints cannot take a slot.
    expect_ok(
        m.ban(&ep("10.2.0.9:10226"), BadData::BadSignature, NOW),
        "ban ok",
    );
    assert!(matches!(
        m.mark_connected(&ep("10.2.0.9:10226"), 10, NOW),
        Err(rl_p2p::peer::manager::ManagerError::Banned(_, _))
    ));
}

#[test]
fn mark_connected_never_relaxes_the_sixteen_cap_when_no_other_network_remains() {
    // A1-R F1 regression (live path): fill two distinct /16s to the cap,
    // then with only same-/16 candidates left in the pool, a 3rd peer into
    // an occupied /16 must be rejected — the old code accepted it because
    // no candidate in another /16 remained.
    let mut m = fresh();
    for h in [
        "10.1.0.1:10226",
        "10.1.0.2:10226",
        "10.9.0.1:10226",
        "10.9.0.2:10226",
    ] {
        expect_ok(m.mark_connected(&ep(h), 10, NOW), "connect ok");
    }
    for i in 4..=6 {
        m.add_candidate(&ep(&format!("10.9.0.{i}:10226")), CandidateSource::Dns);
    }

    assert!(
        matches!(
            m.mark_connected(&ep("10.9.0.3:10226"), 10, NOW),
            Err(rl_p2p::peer::manager::ManagerError::SixteenCap(_))
        ),
        "a 3rd peer into an occupied /16 is rejected (hard cap)"
    );
    assert_eq!(
        m.free_slots(),
        4,
        "slots stay empty rather than break the cap"
    );

    // Same for the other occupied /16.
    assert!(matches!(
        m.mark_connected(&ep("10.1.0.5:10226"), 10, NOW),
        Err(rl_p2p::peer::manager::ManagerError::SixteenCap(_))
    ));
    assert_eq!(m.free_slots(), 4);

    // A fresh /16 still connects — the cap is per-network, not global.
    expect_ok(
        m.mark_connected(&ep("172.16.0.9:10226"), 10, NOW),
        "other /16 ok",
    );
    assert_eq!(m.free_slots(), 3);
}

// ------------------------------------------------------------------ bans

#[test]
fn ban_records_reason_and_expires_after_24h() {
    let target = ep("10.4.0.1:10226");
    let mut m = fresh();
    expect_ok(m.mark_connected(&target, 5, NOW), "connect ok");

    let entry = expect_ok(m.ban(&target, BadData::MalformedMessage, NOW), "ban ok");
    assert_eq!(entry.reason, BadData::MalformedMessage);
    assert_eq!(entry.banned_at, NOW);
    assert_eq!(entry.expires_at, NOW + 86_400);
    assert!(
        !m.is_connected(&target),
        "banning drops the live connection"
    );

    assert!(m.is_banned(&target, NOW));
    assert!(m.is_banned(&target, NOW + 86_399), "23h59m is still banned");
    assert!(
        !m.is_banned(&target, NOW + 86_400),
        "exactly 24h the ban has expired"
    );

    // Reason recorded in the log and in the store record.
    assert_eq!(m.ban_log().len(), 1);
    assert_eq!(m.ban_log()[0].reason, BadData::MalformedMessage);
    assert_eq!(m.ban_log()[0].reason.as_str(), "malformed-message");
    let rec = expect_some(m.store().get(&target), "record exists");
    assert_eq!(rec.banned_until, Some(NOW + 86_400));
    assert_eq!(rec.ban_reason.as_deref(), Some("malformed-message"));

    // Expiry clears the record.
    assert_eq!(expect_ok(m.expire_bans(NOW + 86_400), "expire ok"), 1);
    let rec = expect_some(m.store().get(&target), "record kept");
    assert_eq!(rec.banned_until, None);
    assert_eq!(rec.ban_reason, None);
}

#[test]
fn multiple_bans_keep_one_entry_per_reason() {
    let mut m = fresh();
    expect_ok(
        m.ban(&ep("10.4.0.1:10226"), BadData::InvalidPmt, NOW),
        "ban 1",
    );
    expect_ok(
        m.ban(&ep("10.4.0.1:10226"), BadData::InvalidPowTipWindow, NOW),
        "re-ban extends/replaces",
    );
    expect_ok(
        m.ban(&ep("10.4.0.2:10226"), BadData::BadSignature, NOW),
        "ban 2",
    );
    assert_eq!(m.ban_log().len(), 3);
    assert_eq!(m.ban_log()[1].reason, BadData::InvalidPowTipWindow);
    assert_eq!(m.ban_log()[2].reason, BadData::BadSignature);
    // One store record per endpoint (re-ban updates in place).
    assert_eq!(m.store().load().len(), 2);
}

// -------------------------------------------------------------- stalls

#[test]
fn stalled_range_is_lost_at_ten_seconds_and_reassigned() {
    let mut m = fresh();
    let a = ep("10.5.0.1:10226");
    let b = ep("10.5.0.2:10226");
    let range = RangeId { start: 0, end: 99 };

    m.request_range(&a, range, 0);
    assert_eq!(m.in_flight(), vec![(range, a.clone())]);

    // 9.999 s in: no stall yet.
    assert!(m.collect_stalled(9_999).is_empty());
    assert_eq!(m.in_flight().len(), 1);

    // 10 s: the peer loses the range.
    let stalled = m.collect_stalled(10_000);
    assert_eq!(
        stalled,
        vec![rl_p2p::peer::manager::StalledRange {
            range,
            lost_by: a.clone()
        }]
    );
    assert!(m.in_flight().is_empty(), "range released from a");

    // Another peer takes the range.
    m.request_range(&b, range, 10_000);
    assert_eq!(m.in_flight(), vec![(range, b.clone())]);
}

#[test]
fn advance_resets_the_stall_clock_and_only_the_owner_advances() {
    let mut m = fresh();
    let a = ep("10.5.1.1:10226");
    let b = ep("10.5.1.2:10226");
    let range = RangeId {
        start: 100,
        end: 199,
    };

    m.request_range(&a, range, 0);
    // A non-owning peer cannot advance someone else's range.
    m.advance_range(&b, range, 9_000);
    // 9.99 s after assignment: no stall yet (the non-owner advance had no
    // effect, but we are still inside the 10 s window).
    assert!(
        m.collect_stalled(9_999).is_empty(),
        "9.99 s < 10 s: not stalled"
    );
    assert_eq!(m.in_flight(), vec![(range, a.clone())]);

    // Owner advance resets the clock.
    m.request_range(&a, range, 0);
    m.advance_range(&a, range, 9_500);
    assert!(m.collect_stalled(19_499).is_empty(), "9.99 s after advance");
    assert_eq!(
        m.collect_stalled(19_500).len(),
        1,
        "exactly 10 s after advance"
    );
}

// ---------------------------------------------------------- address book

#[test]
fn in_memory_address_store_round_trips_records() {
    let e1 = ep("10.6.0.1:10226");
    let e2 = ep("10.6.0.2:10226");
    let mut r1 = PeerRecord::new(e1.clone(), NOW);
    r1.score = 12.5;
    r1.services = 1033;
    r1.last_handshake = NOW - 3600;
    let mut r2 = PeerRecord::new(e2.clone(), NOW);
    r2.banned_until = Some(NOW + 600);
    r2.ban_reason = Some("bad-signature".to_string());

    let mut s1 = InMemoryAddressStore::from_records([r1, r2]);
    assert_eq!(s1.len(), 2);

    // save → load round-trip into a fresh store ("restart", in-memory).
    let mut s2 = InMemoryAddressStore::new();
    expect_ok(s1.save(&s1.load()), "save ok");
    expect_ok(s2.save(&s1.load()), "save ok");
    assert_eq!(s2.load(), s1.load());
    assert_eq!(expect_some(s2.get(&e1), "unwrap").score, 12.5);
    assert_eq!(
        expect_some(s2.get(&e2), "unwrap").banned_until,
        Some(NOW + 600)
    );

    assert!(s2.remove(&e1));
    assert_eq!(s2.len(), 1);
    assert!(!s2.remove(&e1), "double remove is false");
}

#[test]
fn manager_persist_rehydrates_cached_peers_across_restart() {
    let good = ep("10.7.0.1:10226");
    let bad = ep("10.7.0.2:10226");
    let mut m = fresh();
    m.add_candidate(&good, CandidateSource::Seed);
    expect_ok(m.mark_connected(&good, 20, NOW), "connect ok");
    m.note_throughput(&good, 1 << 20, 1000);
    expect_ok(m.ban(&bad, BadData::InvalidPmt, NOW), "ban ok");
    expect_ok(m.persist(NOW), "persist ok");

    // "Restart": a fresh manager over the same store.
    let m2 = PeerManager::new(m.store().clone());
    let cached = expect_some(
        m2.candidate_list().into_iter().find(|c| c.endpoint == good),
        "previous good peer is a candidate again",
    );
    assert_eq!(
        cached.source,
        CandidateSource::Cached,
        "tier 0 = cached good"
    );
    assert!(cached.score.value > 0.0, "score carried over");
    assert!(m2.is_banned(&bad, NOW), "ban state survives the restart");
    assert!(!m2.is_banned(&bad, NOW + 86_401), "and it expires");
}

// --------------------------------------------------------- smartnodes

#[test]
fn smartnode_hook_orders_after_cached_and_marks_connections() {
    let mut m = fresh();
    m.add_candidate(&ep("9.9.9.9:10226"), CandidateSource::Cached);
    m.set_smartnodes(&[ep("20.0.0.2:10226"), ep("20.0.0.1:10226")]);

    let list = m.candidate_list();
    assert_eq!(list[0].endpoint, ep("9.9.9.9:10226"), "cached first");
    assert_eq!(list[1].source, CandidateSource::Smartnode);
    assert_eq!(list[2].source, CandidateSource::Smartnode);

    let cp = expect_ok(m.mark_connected(&ep("20.0.0.1:10226"), 30, NOW), "ok");
    assert!(cp.smartnode);
    let cp2 = expect_ok(m.mark_connected(&ep("20.0.0.2:10226"), 30, NOW), "ok");
    assert!(cp2.smartnode, "two smartnodes may share a /16 (cap is 2)");
}

// ------------------------------------------------------------ scoring

#[test]
fn score_records_latency_throughput_and_failures() {
    let mut s = Score::default();
    s.record_handshake(0); // fastest possible: +1000
    s.record_handshake(1_000); // +1
    s.record_throughput(1 << 20, 1_000); // 1 MB/s → ≈ +1.024
    s.record_failure(); // −25
    let expected = 1_000.0 + 1.0 + 1.024 - 25.0;
    assert!(
        (s.value - expected).abs() < 1e-9,
        "score {} != expected {expected}",
        s.value
    );
}

#[test]
fn note_failure_penalizes_candidate_score() {
    let mut m = fresh();
    let t = ep("10.8.0.9:10226");
    m.add_candidate(&t, CandidateSource::Gossip);
    m.note_failure(&t);
    let c = m.candidate_list()[0].clone();
    assert_eq!(c.failed_attempts, 1);
    assert!(c.score.value < 0.0);
}

#[test]
fn throughput_credits_live_peer_score() {
    let mut m = fresh();
    let t = ep("10.8.1.9:10226");
    let before = expect_ok(m.mark_connected(&t, 100, NOW), "ok").score.value;
    m.note_throughput(&t, 1 << 20, 1_000);
    let after = m.connected()[0].score.value;
    assert!(after > before);
}
