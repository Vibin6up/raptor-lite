//! Peer persistence across restart (P2-A5-1): good peers, scores and bans
//! must survive close/reopen of `chain.sqlite` via the sqlite
//! [`SqliteAddressStore`] on A2's `peers` table, so `PeerManager` keeps
//! them across restarts (rl-p2p sits below rl-spv and cannot do this itself).
//!
//! The "restart" pattern mirrors A1's `manager_persist_rehydrates`: persist,
//! drop the manager (closing the store), open a fresh store over the same
//! file, and check that the records — including the ban and its expiry —
//! are intact.
#![forbid(unsafe_code)]
// clippy's `allow-unwrap-in-tests` (clippy.toml) only covers code inside #[test]
// fns; the helpers here live outside them. Panicking on a broken fixture is
// the intended test behaviour, so relax the workspace deny for this file only.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rl_p2p::peer::address::{AddressStore, PeerRecord};
use rl_p2p::peer::manager::{BadData, CandidateSource, PeerManager};
use rl_p2p::peer::transport::Endpoint;
use rl_spv::peers::SqliteAddressStore;

/// Arbitrary "now" in seconds (2023-11-14 UTC-ish; well past epoch).
const NOW: u32 = 1_700_000_000;
/// A1's ban duration: 24 hours.
const BAN_SECS: u32 = 86_400;

fn ep(s: &str) -> Endpoint {
    Endpoint::parse(s).unwrap()
}

fn db_path(tag: &str) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    std::env::temp_dir().join(format!(
        "rl-spv-peers-persist-{}-{}-{tag}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ))
}

#[test]
fn peers_and_bans_survive_a_restart() {
    let db = db_path("manager");

    // ---- session 1: learn a good peer, ban a bad one, persist ------------
    let mut m = PeerManager::new(SqliteAddressStore::open(&db).unwrap());
    let good = ep("10.7.0.1:10226");
    let bad = ep("10.7.0.2:10226");
    m.add_candidate(&good, CandidateSource::Seed);
    m.mark_connected(&good, 100, NOW).unwrap();
    m.ban(&bad, BadData::InvalidPmt, NOW).unwrap();
    m.persist(NOW).unwrap();
    drop(m); // closes the store

    // ---- session 2 ("restart"): a fresh store over the same file ---------
    let store = SqliteAddressStore::open(&db).unwrap();

    // The good peer's record is intact: handshake time + score carried.
    let rec = store.get(&good).expect("good peer persisted");
    assert_eq!(rec.last_handshake, NOW, "last_handshake carried");
    assert!(rec.banned_until.is_none(), "good peer not banned");
    assert!(rec.score > 0.0, "score carried: {}", rec.score);

    // The bad peer's record carries the ban, with its 24h expiry intact.
    let bad_rec = store.get(&bad).expect("bad peer persisted");
    assert_eq!(
        bad_rec.banned_until,
        Some(NOW + BAN_SECS),
        "ban expiry survived the restart"
    );
    assert!(bad_rec.ban_reason.is_some(), "ban reason recorded");

    // PeerManager rehydrates from the same store: the good peer returns as a
    // Cached candidate, the bad one stays banned until the expiry.
    let m2 = PeerManager::new(store);
    let cached = m2
        .candidate_list()
        .into_iter()
        .find(|c| c.endpoint == good)
        .expect("good peer reappears as a candidate");
    assert_eq!(cached.source, CandidateSource::Cached);
    assert!(cached.score.value > 0.0, "candidate score rehydrated");

    assert!(m2.is_banned(&bad, NOW), "ban active at 'now'");
    assert!(
        !m2.is_banned(&bad, NOW + BAN_SECS + 1),
        "ban expired 24h later"
    );
}

#[test]
fn address_store_roundtrip_includes_reason_escaping() {
    let db = db_path("roundtrip");
    let mut store = SqliteAddressStore::open(&db).unwrap();
    assert!(store.load().is_empty(), "fresh db has no peers");

    let recs = vec![
        PeerRecord {
            endpoint: ep("10.9.0.1:10226"),
            services: 1,
            score: 1.5,
            first_seen: NOW,
            last_handshake: NOW,
            banned_until: None,
            ban_reason: None,
        },
        PeerRecord {
            endpoint: ep("10.9.0.2:10226"),
            services: 1,
            score: 0.0,
            first_seen: NOW,
            last_handshake: NOW,
            banned_until: Some(NOW + 3600),
            // The pack format joins fields with ':', so a reason containing
            // ':' must be escaped and survive the round trip byte-for-byte.
            ban_reason: Some("linkage:bad:hash".to_string()),
        },
    ];
    store.save(&recs).unwrap();

    let loaded = store.load();
    assert_eq!(loaded.len(), 2, "both records round-trip");
    let by_host: std::collections::HashMap<&str, &PeerRecord> = loaded
        .iter()
        .map(|r| (r.endpoint.host.as_str(), r))
        .collect();
    let clean = by_host.get("10.9.0.1").expect("first record");
    assert_eq!(clean.score, 1.5);
    assert_eq!(clean.banned_until, None);
    let banned = by_host.get("10.9.0.2").expect("second record");
    assert_eq!(banned.banned_until, Some(NOW + 3600));
    assert_eq!(
        banned.ban_reason.as_deref(),
        Some("linkage:bad:hash"),
        "':'-containing reason survives the escape/unescape round trip"
    );

    // save() is a full snapshot: replacing the contents drops the old rows.
    store.save(&recs[..1]).unwrap();
    assert_eq!(store.load().len(), 1, "save replaces the snapshot");
}
