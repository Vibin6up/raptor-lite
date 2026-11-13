//! SML robustness tests (card P5-FX-017a, Fable finding 017 items 1–3).
//!
//! A scripted fetcher (no network) proves:
//!
//! 1. peer rotation with verification — peer 0's decodable diff fails
//!    `apply_diff` (wrong `merkleRootMNList`) and peer 1's right diff
//!    finishes the attempt in the SAME run;
//! 2. the base fallback ladder — a stored base no peer can extend falls
//!    through to a valid zero-base reply within one `run`;
//! 3. the overall per-fetch deadline — a peer that keeps the link alive
//!    (pings, never the diff) cannot hold a fetch past the deadline;
//! 4. the startup stop flag checked inside the read loop — a stop set
//!    mid-fetch returns promptly, well before the deadline.
//
// Clippy's `allow-expect-in-tests` (clippy.toml) covers only code inside
// `#[test]` functions; the helpers below also panic on mismatch, so the
// file-level allow restores that policy for them.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rl_p2p::mn::{FinalCommitment, MnListDiff, SmlEntry as WireSmlEntry};
use rl_p2p::peer::transport::Endpoint;
use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{Decodable, Decoder};
use rl_primitives::hash::Hash256;
use rl_spv::scan::scanner::set_stop_flag;
use rl_spv::sml::store::SmlStore;
use rl_spv::sml::sync::{SliceHeaders, SmlSync};
use rl_spv::sml::{MnListFetcher, SmlError, SmlState, apply_diff};
use rl_spv::store::migrations::migrate;
use rusqlite::Connection;

const PORT: u16 = 9999;

/// A long-enough simulated "peer keeps answering but never sends the
/// diff" hang — always longer than any test deadline.
const HANG: Duration = Duration::from_secs(3600);

/// The regtest vector chain (same fixtures as sml_sync.rs): a full list
/// onto fresh state at height 1, one incremental at height 2.
struct Fixture {
    full: MnListDiff,
    incr: MnListDiff,
    header1: BlockHeader,
    header2: BlockHeader,
}

fn regtest_fixture() -> Fixture {
    const REGTEST_FULL: &str = "regtest_full_base0_tip.json";
    const REGTEST_INCR: &str = "regtest_incremental_59c1789ab790864e_881f3940d9262036.json";

    fn load(name: &str) -> serde_json::Value {
        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let path = manifest.join("../../test-vectors/mnlistdiff").join(name);
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
    }

    fn hex_bytes(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    fn decode_diff(v: &serde_json::Value) -> MnListDiff {
        let payload = hex_bytes(v["raw_payload_hex"].as_str().unwrap());
        let mut d = Decoder::new(payload.as_slice());
        MnListDiff::decode(&mut d).unwrap()
    }

    use rl_spv::sml::cbtx_proof_root;

    let full_v = load(REGTEST_FULL);
    let incr_v = load(REGTEST_INCR);
    let full = decode_diff(&full_v);
    let incr = decode_diff(&incr_v);

    let header1 = BlockHeader {
        version: 0x2000_0000,
        prev_block: Hash256::ZERO,
        merkle_root: cbtx_proof_root(&full).expect("full coinbase PMT verifies"),
        time: 0,
        bits: 0,
        nonce: 0,
    };
    let header2 = BlockHeader {
        version: 0x2000_0000,
        prev_block: header1.hash(),
        merkle_root: cbtx_proof_root(&incr).expect("incremental coinbase PMT verifies"),
        time: 0,
        bits: 0,
        nonce: 0,
    };

    let mut full = full;
    full.block_hash = header1.hash();
    let mut incr = incr;
    incr.base_block_hash = header1.hash();
    incr.block_hash = header2.hash();

    Fixture {
        full,
        incr,
        header1,
        header2,
    }
}

/// Flip one byte of the coinbase payload's `merkleRootMNList` (offset 6 of
/// the `CoinbaseV2` extra payload: u16 version, i32 height, then the two
/// 32-byte roots). The diff still decodes and its PMT still verifies —
/// `apply_diff` fails the list-root check instead.
fn wrong_mnlist_root(mut diff: MnListDiff) -> MnListDiff {
    diff.cb_tx.extra[6] ^= 0xFF;
    diff
}

/// The full-list diff that ends at height 2: the same coinbase (and PMT)
/// as the incremental — it is the SAME block — but base zero and the full
/// final entry/quorum sets, as Core would serve it to a zero-base
/// requester. Built from the state the vector chain reaches.
fn full_at_height2(fx: &Fixture) -> MnListDiff {
    let state_h1 = apply_diff(&SmlState::empty(), &fx.full, &fx.header1, 1).unwrap();
    let state_h2 = apply_diff(&state_h1, &fx.incr, &fx.header2, 2).unwrap();
    let mn_list: Vec<WireSmlEntry> = state_h2
        .entries()
        .values()
        .map(|e| WireSmlEntry {
            pro_reg_tx_hash: e.pro_reg_tx_hash,
            confirmed_hash: e.confirmed_hash,
            service: e.net_addr,
            port: e.port,
            pub_key_operator: e.operator_pub_key,
            key_id_voting: e.key_id_voting,
            is_valid: e.is_valid,
        })
        .collect();
    let new_quorums: Vec<FinalCommitment> = state_h2
        .quorum_commitments()
        .iter()
        .map(|c| {
            FinalCommitment::decode(&mut Decoder::new(&c.raw)).expect("stored commitment decodes")
        })
        .collect();
    MnListDiff {
        base_block_hash: Hash256::ZERO,
        block_hash: fx.header2.hash(),
        mtree: fx.incr.mtree.clone(),
        cb_tx: fx.incr.cb_tx.clone(),
        deleted_mns: vec![],
        mn_list,
        deleted_quorums: vec![],
        new_quorums,
    }
}

fn sanity_check_full(fx: &Fixture) {
    // A full-list diff built for height 2 must apply onto a fresh state
    // to exactly the state the full→incremental walk reaches (same block,
    // same commitments — Core serves both shapes for one tip).
    let f2 = full_at_height2(fx);
    let st = apply_diff(&SmlState::empty(), &f2, &fx.header2, 2).unwrap();
    let s1 = apply_diff(&SmlState::empty(), &fx.full, &fx.header1, 1).unwrap();
    let expected = apply_diff(&s1, &fx.incr, &fx.header2, 2).unwrap();
    assert_eq!(st.height(), expected.height());
    assert_eq!(st.block_hash(), expected.block_hash());
    assert_eq!(st.entries().len(), expected.entries().len());
    assert_eq!(
        st.quorum_commitments().len(),
        expected.quorum_commitments().len()
    );
}

/// The reply policy of [`ScriptFetcher`]: (endpoint, base) → the diff the
/// "peer" serves.
type Responder = dyn Fn(&str, Hash256) -> Result<MnListDiff, SmlError> + Send + Sync;

/// Scripted fetcher: every call is logged as (endpoint, base); the reply
/// comes from `respond` after an optional simulated stall (`delay` — the
/// "peer answers pings but never the diff" hang).
#[derive(Clone)]
struct ScriptFetcher {
    respond: Arc<Responder>,
    delay: Duration,
    calls: Arc<Mutex<Vec<(String, Hash256)>>>,
}

impl ScriptFetcher {
    fn new(respond: Arc<Responder>, delay: Duration) -> Self {
        Self {
            respond,
            delay,
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn log(&self) -> Arc<Mutex<Vec<(String, Hash256)>>> {
        self.calls.clone()
    }
}

impl MnListFetcher for ScriptFetcher {
    fn fetch_diff<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        base: Hash256,
        _block: Hash256,
    ) -> Pin<Box<dyn Future<Output = Result<MnListDiff, SmlError>> + Send + 'a>>
    where
        Self: 'a,
    {
        let who = format!("{}:{}", endpoint.host, endpoint.port);
        let calls = self.calls.clone();
        let respond = self.respond.clone();
        let delay = self.delay;
        Box::pin(async move {
            calls.lock().unwrap().push((who.clone(), base));
            if delay != Duration::ZERO {
                tokio::time::sleep(delay).await;
            }
            respond(&who, base)
        })
    }
}

/// A fresh in-memory database already migrated to the current schema.
fn migrated_db() -> Connection {
    let conn = Connection::open(":memory:").unwrap();
    migrate(&conn).unwrap();
    conn
}

/// Item 1: peer 0 answers with a DECODABLE diff whose coinbase
/// `merkleRootMNList` is wrong (it fails `apply_diff`'s list-root check);
/// peer 1 answers with the right diff. The same `run` finishes the attempt
/// on peer 1 — a single bad peer no longer kills the SML phase.
#[tokio::test]
async fn bad_root_peer_rotates_to_good_peer_in_same_attempt() {
    let fx = regtest_fixture();
    let h1 = fx.header1.hash();
    let bad = wrong_mnlist_root(fx.full.clone());

    let fetcher = ScriptFetcher::new(
        Arc::new(move |who, base| {
            assert_eq!(base, Hash256::ZERO, "target 1 needs the full list");
            if who.starts_with("bad") {
                Ok(bad.clone())
            } else {
                Ok(fx.full.clone())
            }
        }),
        Duration::ZERO,
    );
    let log = fetcher.log();
    let sync = SmlSync::with_fetcher(fetcher);
    let pairs = [(1u64, fx.header1)];
    let headers = SliceHeaders::new(&pairs);
    let peers = vec![Endpoint::new("bad", PORT), Endpoint::new("good", PORT)];

    let db = migrated_db();
    // tip 9 → target 9 − 8 = 1: exactly the one height of the card's
    // scenario.
    let applied = sync
        .run(&db, &headers, 9, &peers)
        .await
        .expect("the run must succeed despite peer 0's bad root");
    assert_eq!(applied, 1);

    // Peer 1 was asked, in the same attempt, after peer 0's reply failed
    // verification.
    let calls = log.lock().unwrap();
    let who = calls.iter().map(|(w, _)| w.as_str()).collect::<Vec<_>>();
    assert_eq!(who, ["bad:9999", "good:9999"]);

    // And the STORED result comes from the good peer's diff.
    let state = SmlStore::load_latest(&db)
        .unwrap()
        .expect("a latest snapshot row");
    assert_eq!(state.height(), 1);
    assert_eq!(state.block_hash(), h1);
}

/// Item 2: a stored base (the height-1 snapshot) that NO peer can extend —
/// every incremental reply is rejected — falls down the ladder to the
/// zero-base rung within the same `run`, and a valid full-list reply there
/// completes the sync.
#[tokio::test]
async fn stored_base_no_peer_can_extend_ladder_falls_to_zero_base() {
    let fx = regtest_fixture();
    let h1 = fx.header1.hash();
    let h2 = fx.header2.hash();
    let full2 = full_at_height2(&fx);

    // Seed the store: the latest snapshot is the height-1 state.
    let db = migrated_db();
    let state_h1 = apply_diff(&SmlState::empty(), &fx.full, &fx.header1, 1).unwrap();
    SmlStore::save(&db, &state_h1).unwrap();

    // Every peer refuses to extend base h1 (serves the full-list diff,
    // whose zero base mismatches the stored base → `BaseMismatch`), but
    // both serve the valid zero-base full list for height 2.
    let fetcher = ScriptFetcher::new(
        Arc::new(move |_who, base| {
            if base == h1 {
                Err(SmlError::BaseMismatch {
                    diff_base: "(zero)".into(),
                    state_base: h1.to_display_hex(),
                })
            } else {
                assert_eq!(base, Hash256::ZERO, "ladder reached the zero base");
                Ok(full2.clone())
            }
        }),
        Duration::ZERO,
    );
    let log = fetcher.log();
    let sync = SmlSync::with_fetcher(fetcher);
    let pairs = [(2u64, fx.header2)];
    let headers = SliceHeaders::new(&pairs);
    let peers = vec![Endpoint::new("p0", PORT), Endpoint::new("p1", PORT)];

    let applied = sync
        .run(&db, &headers, 10, &peers)
        .await
        .expect("the ladder must carry the run through");
    assert_eq!(applied, 1);

    // Both peers were asked for the stored base (both refused), then the
    // zero-base reply completed the height.
    let calls = log.lock().unwrap();
    let bases: Vec<Hash256> = calls.iter().map(|(_, b)| *b).collect();
    assert_eq!(bases.len(), 3, "p0(h1) p1(h1) then the zero-base rung");
    assert!(
        bases[0] == h1 && bases[1] == h1,
        "first rung tried both peers"
    );
    assert_eq!(bases[2], Hash256::ZERO, "second rung is the zero base");

    // The stored result is the height-2 state, reached from zero base.
    let state = SmlStore::load_latest(&db)
        .unwrap()
        .expect("a latest snapshot row");
    assert_eq!(state.height(), 2);
    assert_eq!(state.block_hash(), h2);
}

/// A full-list diff for a later height must verify exactly like the walk
/// that reached that height — otherwise the ladder's zero-base rung would
/// apply a list the coinbase does not commit to.
#[test]
fn zero_base_full_list_at_height2_verifies_like_the_walk() {
    let fx = regtest_fixture();
    sanity_check_full(&fx);
}

/// Item 3: a peer that keeps the link alive (a ping every 100 s in the
/// wild — here simulated as a read that never yields the diff) used to
/// hold a fetch forever, because only the per-frame timeout bound it. Now
/// one overall deadline bounds it: 60 s for a diff, 120 s for a zero-base
/// list (production). The test shortens the deadlines and asserts the
/// fetch gives up long before the hang would end.
#[tokio::test]
async fn alive_peer_without_diff_hits_the_overall_deadline() {
    let fetcher = ScriptFetcher::new(
        Arc::new(move |_who, _base| {
            Err(SmlError::Wire {
                endpoint: "never".into(),
                reason: "unreachable — the stall hangs first".into(),
            })
        }),
        HANG, // the "peer" answers forever but never sends the diff
    );
    let sync = SmlSync::with_fetcher(fetcher).with_fetch_deadlines(
        Duration::from_secs(2), // diff deadline (production: 60 s)
        Duration::from_secs(2), // zero-base deadline (production: 120 s)
    );
    // The header's content never matters here — the fetch dies on the
    // deadline before any verification runs.
    let hdr1 = BlockHeader {
        version: 0,
        prev_block: Hash256::ZERO,
        merkle_root: Hash256::ZERO,
        time: 0,
        bits: 0,
        nonce: 0,
    };
    let pairs = [(1u64, hdr1)];
    let headers = SliceHeaders::new(&pairs);
    let peers = vec![Endpoint::new("pingy", PORT)];

    let db = migrated_db();
    let started = Instant::now();
    let err = sync
        .run(&db, &headers, 10, &peers)
        .await
        .expect_err("no diff arrives");
    let elapsed = started.elapsed();

    // The fetch returned within the deadline window (not the 1 h hang).
    assert!(
        elapsed < Duration::from_secs(5),
        "the deadline must fire, took {elapsed:?}"
    );
    match err {
        SmlError::Wire { reason, .. } => {
            assert!(
                reason.contains("deadline"),
                "the fetch must end on the overall deadline, got: {reason}"
            );
        }
        other => panic!("expected the Wire deadline error, got {other:?}"),
    }
}

/// Item 3 (stop flag): the startup stop flag is checked INSIDE the fetch
/// read loop. A stop set mid-fetch ends the run promptly — far before the
/// (generous) deadline — so a stuck peer cannot hold the startup sequence
/// past a requested stop.
#[tokio::test]
async fn stop_flag_set_mid_fetch_returns_promptly() {
    let fetcher = ScriptFetcher::new(
        Arc::new(move |_who, _base| {
            Err(SmlError::Wire {
                endpoint: "never".into(),
                reason: "unreachable — the stall hangs first".into(),
            })
        }),
        HANG,
    );
    // Generous deadlines: the stop must win, not the timeout.
    let sync = SmlSync::with_fetcher(fetcher)
        .with_fetch_deadlines(Duration::from_secs(60), Duration::from_secs(60));
    // As above: the header only unblocks the loop down to the fetch.
    let hdr1 = BlockHeader {
        version: 0,
        prev_block: Hash256::ZERO,
        merkle_root: Hash256::ZERO,
        time: 0,
        bits: 0,
        nonce: 0,
    };
    let pairs = [(1u64, hdr1)];
    let headers = SliceHeaders::new(&pairs);
    let peers = vec![Endpoint::new("slow", PORT)];

    let db = migrated_db();
    let flag = Arc::new(AtomicBool::new(false));
    set_stop_flag(Some(flag.clone()));
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        flag.store(true, Ordering::SeqCst);
    });

    let started = Instant::now();
    let err = sync
        .run(&db, &headers, 10, &peers)
        .await
        .expect_err("stopped mid-fetch");
    let elapsed = started.elapsed();
    set_stop_flag(None); // don't leak the flag into other tests

    assert!(
        elapsed < Duration::from_secs(5),
        "the stop must end the fetch promptly, took {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(60),
        "the stop must beat the deadline"
    );
    match err {
        SmlError::Wire { reason, .. } => {
            assert!(
                reason.contains("stop"),
                "the fetch must end on the stop flag, got: {reason}"
            );
        }
        other => panic!("expected the Wire stop error, got {other:?}"),
    }
}
