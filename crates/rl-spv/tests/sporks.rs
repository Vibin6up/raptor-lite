//! P3-A3 spork tests (spec 07 / PLAN §3.7, card P3-A3).
//!
//! Offline (always run):
//! - `live_sporks_verify_mainnet` — every `live_sporks.json` entry verifies
//!   against the mainnet spork address;
//! - `flipped_fields_rejected` — a flipped value, time or signature byte is
//!   rejected;
//! - `wrong_network_rejected` — mainnet signatures fail against the regtest
//!   spork address;
//! - `spork22_decodes_to_plan_fees` — mainnet spork 22 decodes to the 100 RTM
//!   futures fee PLAN §6.7 gives (plus the 100 RTM asset fee);
//! - `store_newer_time_wins` — `sporks`-table upsert semantics (strictly
//!   newer `time_signed` wins);
//! - `is_active_is_strict` — `value < adjusted_now`, strict.
//!
//! Live (needs the regtest env — the gate runs with it up, like the other
//! `_live` tests; if down, the test brings it up first and leaves it up):
//! - `regtest_sporks_verify_then_mode_mainnet` — spork messages fetched from
//!   a live node verify against the regtest address and store; after
//!   `regtest mode mainnet`, sporks 2 and 19 report inactive. Restores
//!   `mode full` afterwards.
//!
//! ```sh
//! cargo test -p rl-spv --test sporks -- --exact regtest_sporks_verify_then_mode_mainnet --test-threads=1
//! ```

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rl_p2p::peer::transport::{Endpoint, Proxy};
use rl_p2p::spork::Spork;
use rl_primitives::network::Params;
use rl_spv::sporks::{SPORK_22_SPECIAL_TX_FEE, SpecialTxFee, fetch::fetch_sporks};
use rl_spv::store::Store;
use rusqlite::Connection;

/// Serializes the live test against any future sibling sharing the one
/// regtest env (poison-tolerant, as `chainlock_live` does).
static LIVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_live() -> std::sync::MutexGuard<'static, ()> {
    LIVE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn fresh_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!("rl-sporks-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// xtask regtest verb (runs from this worktree's repo root).
fn xtask_regtest(verb: &str, extra: &[&str]) -> Output {
    let mut cmd = vec!["run", "--package", "xtask", "--", "regtest", verb];
    cmd.extend_from_slice(extra);
    let out = Command::new("cargo")
        .args(&cmd)
        .current_dir(repo_root())
        .output()
        .unwrap();
    if !out.status.success() {
        eprintln!("xtask {verb}: {}", String::from_utf8_lossy(&out.stderr));
    }
    out
}

fn parse_json(out: &str) -> serde_json::Value {
    serde_json::from_str::<serde_json::Value>(out).unwrap_or(serde_json::Value::Null)
}

/// The harness env file (written by `regtest up`).
fn regtest_env() -> serde_json::Value {
    let p = repo_root().join("tools/regtest/regtest-env.json");
    let body = std::fs::read_to_string(&p)
        .unwrap_or_else(|e| panic!("read {}: {e} (run `cargo xtask regtest up`)", p.display()));
    serde_json::from_str(&body).unwrap_or_else(|e| panic!("parse env.json: {e}"))
}

fn hex_to_bytes(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() / 2);
    for i in 0..s.len() / 2 {
        out.push(u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap());
    }
    out
}

/// All entries of `test-vectors/sporks/live_sporks.json` (locked corpus: the
/// `vectors check` gate step fails any change).
fn read_live_sporks() -> Vec<Spork> {
    let path = repo_root().join("test-vectors/sporks/live_sporks.json");
    let raw =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let arr = doc["sporks"]
        .as_array()
        .unwrap_or_else(|| panic!("no sporks array in {path:?}"));
    assert!(!arr.is_empty(), "live_sporks.json is empty");
    arr.iter()
        .map(|e| Spork {
            spork_id: e["spork_id"].as_i64().unwrap() as i32,
            value: e["value"].as_i64().unwrap(),
            time_signed: e["time_signed"].as_i64().unwrap(),
            signature: hex_to_bytes(e["signature"].as_str().unwrap()),
        })
        .collect()
}

#[test]
fn live_sporks_verify_mainnet() {
    for s in read_live_sporks() {
        rl_spv::sporks::verify(&s, &Params::MAINNET).unwrap_or_else(|e| {
            panic!(
                "spork {} (value {}) failed to verify: {e}",
                s.spork_id, s.value
            )
        });
    }
}

#[test]
fn flipped_fields_rejected() {
    let s22 = read_live_sporks()
        .into_iter()
        .find(|s| s.spork_id == SPORK_22_SPECIAL_TX_FEE)
        .expect("spork 22 in live_sporks.json");

    let mut flipped_value = s22.clone();
    flipped_value.value += 1;
    assert!(
        rl_spv::sporks::verify(&flipped_value, &Params::MAINNET).is_err(),
        "flipped value must not verify"
    );

    let mut flipped_time = s22.clone();
    flipped_time.time_signed -= 1;
    assert!(
        rl_spv::sporks::verify(&flipped_time, &Params::MAINNET).is_err(),
        "flipped time_signed must not verify"
    );

    let mut flipped_sig = s22.clone();
    flipped_sig.signature[10] ^= 0x01;
    assert!(
        rl_spv::sporks::verify(&flipped_sig, &Params::MAINNET).is_err(),
        "flipped signature byte must not verify"
    );

    // A truncated signature is malformed (Core rejects non-65-byte blobs).
    let mut truncated = s22.clone();
    truncated.signature.truncate(64);
    assert!(
        matches!(
            rl_spv::sporks::verify(&truncated, &Params::MAINNET),
            Err(rl_spv::sporks::SporkError::BadSignature)
        ),
        "truncated signature must be BadSignature"
    );
}

#[test]
fn wrong_network_rejected() {
    // Every mainnet signature recovers the mainnet spork signer; none of
    // them can match the regtest spork address.
    for s in read_live_sporks() {
        assert!(
            rl_spv::sporks::verify(&s, &Params::REGTEST).is_err(),
            "mainnet spork {} must not verify against the regtest address",
            s.spork_id
        );
    }
}

#[test]
fn spork22_decodes_to_plan_fees() {
    let s22 = read_live_sporks()
        .into_iter()
        .find(|s| s.spork_id == SPORK_22_SPECIAL_TX_FEE)
        .expect("spork 22 in live_sporks.json");
    // PLAN §6.7: the special fee from spork 22 is 100 RTM today.
    assert_eq!(
        s22.value, 25_700,
        "live spork 22 value changed — recheck PLAN §6.7"
    );
    assert_eq!(
        rl_spv::sporks::decode_special_tx_fee(s22.value),
        SpecialTxFee {
            futures_fee_rtm: 100,
            asset_fee_rtm: 100
        }
    );
}

/// P4F-2: Core's fee rule (src/future/fee.cpp:14-19) — the decoded fee
/// only while the spork is active. An OFF spork stores a future
/// timestamp (the year-2100 default 4070908800 = 0xF2A52380); decoded
/// blindly it would read as 128 RTM futures / 35 RTM asset.
#[test]
fn special_fee_is_zero_while_the_spork_is_inactive() {
    let now = 1_762_000_000; // any "now"; the values below are relative
    // Year 2100 (Core's OFF default, src/spork.h:80): inactive.
    assert_eq!(
        rl_spv::sporks::special_fee_when_active(4_070_908_800, now),
        SpecialTxFee {
            futures_fee_rtm: 0,
            asset_fee_rtm: 0
        }
    );
    // The boundary is strict (IsSporkActive: `value < adjusted_now`):
    // `value == now` is not active.
    assert_eq!(
        rl_spv::sporks::special_fee_when_active(now, now),
        SpecialTxFee {
            futures_fee_rtm: 0,
            asset_fee_rtm: 0
        }
    );
    // Active (value < now): the decoded bytes — mainnet-today vector
    // (25700 → 100 RTM each) and the regtest harness value (25600 →
    // 0 RTM futures / 100 RTM asset).
    assert_eq!(
        rl_spv::sporks::special_fee_when_active(25_700, now),
        SpecialTxFee {
            futures_fee_rtm: 100,
            asset_fee_rtm: 100
        }
    );
    assert_eq!(
        rl_spv::sporks::special_fee_when_active(25_600, now),
        SpecialTxFee {
            futures_fee_rtm: 0,
            asset_fee_rtm: 100
        }
    );
}

fn fresh_db() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    rl_spv::store::migrations::migrate(&conn).unwrap();
    conn
}

fn dummy_sig() -> Vec<u8> {
    vec![0x20u8]
        .into_iter()
        .chain(std::iter::repeat(0u8))
        .take(65)
        .collect()
}

fn spork_msg(id: i32, value: i64, ts: i64) -> Spork {
    Spork {
        spork_id: id,
        value,
        time_signed: ts,
        signature: dummy_sig(),
    }
}

#[test]
fn store_newer_time_wins() {
    let conn = fresh_db();
    let old = spork_msg(10001, 0, 1_000);
    let newer = spork_msg(10001, 4_070_908_800, 2_000);
    rl_spv::sporks::insert(&conn, &old).unwrap();
    assert_eq!(rl_spv::sporks::stored_value(&conn, 10001).unwrap(), Some(0));
    rl_spv::sporks::insert(&conn, &newer).unwrap();
    assert_eq!(
        rl_spv::sporks::stored_value(&conn, 10001).unwrap(),
        Some(4_070_908_800)
    );

    // An older message is dropped (Core: "seen").
    rl_spv::sporks::insert(&conn, &old).unwrap();
    assert_eq!(
        rl_spv::sporks::stored_value(&conn, 10001).unwrap(),
        Some(4_070_908_800)
    );

    // An equal timestamp is dropped too — strictly newer wins.
    let same_ts = spork_msg(10001, 1234, 2_000);
    rl_spv::sporks::insert(&conn, &same_ts).unwrap();
    assert_eq!(
        rl_spv::sporks::stored_value(&conn, 10001).unwrap(),
        Some(4_070_908_800)
    );

    // A different id coexists; an unknown id reads as None.
    rl_spv::sporks::insert(&conn, &spork_msg(10002, 5, 50)).unwrap();
    assert_eq!(rl_spv::sporks::stored_value(&conn, 10002).unwrap(), Some(5));
    assert_eq!(rl_spv::sporks::stored_value(&conn, 99_999).unwrap(), None);
}

#[test]
fn is_active_is_strict() {
    let conn = fresh_db();
    rl_spv::sporks::insert(&conn, &spork_msg(10001, 1000, 1)).unwrap();
    assert!(rl_spv::sporks::is_active(&conn, 10001, 1001).unwrap());
    assert!(
        !rl_spv::sporks::is_active(&conn, 10001, 1000).unwrap(),
        "value == adjusted_now must be inactive (strict)"
    );
    assert!(!rl_spv::sporks::is_active(&conn, 10001, 999).unwrap());
    // No stored value: inactive (Core's OFF defaults are year 2100).
    assert!(!rl_spv::sporks::is_active(&conn, 10002, 4_000_000_000).unwrap());
    // value 0 = "on": 0 < any positive adjusted time.
    rl_spv::sporks::insert(&conn, &spork_msg(10002, 0, 1)).unwrap();
    assert!(rl_spv::sporks::is_active(&conn, 10002, 1).unwrap());
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // live lock held across the fetch await: single-flight over the shared regtest env
async fn regtest_sporks_verify_then_mode_mainnet() {
    let _lock = lock_live();
    // Bring the env up if needed (the gate runs with it already up; manual
    // runs of just this binary work too). Leave it up at the end.
    let st = xtask_regtest("status", &[]);
    let st = parse_json(&String::from_utf8_lossy(&st.stdout));
    if st.get("up").and_then(|x| x.as_bool()) != Some(true) {
        let up = xtask_regtest("up", &[]);
        assert!(
            up.status.success(),
            "regtest up failed: {}",
            String::from_utf8_lossy(&up.stderr)
        );
    }
    let env = regtest_env();
    let p2p = env["nodes"][0]["p2p_port"].as_u64().unwrap() as u16;
    let ep = Endpoint::new("127.0.0.1", p2p);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    let dir = fresh_dir("sporks");
    let store = Store::open_cold(&dir, 0).unwrap_or_else(|e| panic!("cold open: {e}"));
    let db = store.db();

    // 1. Default (full) mode: every spork message verifies against the
    //    regtest address and stores through Store::db().
    let sporks = fetch_sporks(
        &Params::REGTEST,
        &ep,
        Proxy::None,
        Duration::from_secs(10),
        Duration::from_secs(45),
    )
    .await
    .unwrap_or_else(|e| panic!("fetch (full mode): {e}"));
    assert!(
        !sporks.is_empty(),
        "no spork messages from the regtest node"
    );
    let mut seen = HashSet::new();
    for s in &sporks {
        rl_spv::sporks::verify(s, &Params::REGTEST).unwrap_or_else(|e| {
            panic!(
                "regtest spork {} (value {}) failed: {e}",
                s.spork_id, s.value
            )
        });
        rl_spv::sporks::insert(db, s).unwrap();
        seen.insert(s.spork_id);
    }
    for id in [10001i32, 10002, 10016, 10018, 10021] {
        assert!(
            seen.contains(&id),
            "spork {id} missing from the env's messages"
        );
    }
    // Full mode: sporks 2/19 active (value 0); spork 22 = 25600 (fee spork).
    assert!(
        rl_spv::sporks::is_active(db, 10001, now).unwrap(),
        "spork 2 must be active in full mode"
    );
    assert!(
        rl_spv::sporks::is_active(db, 10018, now).unwrap(),
        "spork 19 must be active in full mode"
    );
    assert_eq!(
        rl_spv::sporks::stored_value(db, SPORK_22_SPECIAL_TX_FEE).unwrap(),
        Some(25_600)
    );
    assert_eq!(
        rl_spv::sporks::decode_special_tx_fee(25_600),
        SpecialTxFee {
            futures_fee_rtm: 0,
            asset_fee_rtm: 100
        }
    );

    // 2. `mode mainnet`: the harness re-signs sporks 2+19 with the off
    //    timestamp (year 2100) — strictly newer, so they win on re-fetch.
    let o = xtask_regtest("mode", &["mainnet"]);
    assert!(
        o.status.success(),
        "mode mainnet failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );

    // 3. Re-fetch: everything still verifies against the regtest address;
    //    sporks 2 and 19 now report inactive.
    let sporks2 = fetch_sporks(
        &Params::REGTEST,
        &ep,
        Proxy::None,
        Duration::from_secs(10),
        Duration::from_secs(45),
    )
    .await
    .unwrap_or_else(|e| panic!("fetch (mode mainnet): {e}"));
    for s in &sporks2 {
        rl_spv::sporks::verify(s, &Params::REGTEST).unwrap_or_else(|e| {
            panic!("regtest spork {} failed after mode switch: {e}", s.spork_id)
        });
        rl_spv::sporks::insert(db, s).unwrap();
    }
    assert!(
        !rl_spv::sporks::is_active(db, 10001, now).unwrap(),
        "spork 2 must be inactive in mode mainnet"
    );
    assert!(
        !rl_spv::sporks::is_active(db, 10018, now).unwrap(),
        "spork 19 must be inactive in mode mainnet"
    );
    assert!(
        rl_spv::sporks::is_active(db, SPORK_22_SPECIAL_TX_FEE, now).unwrap(),
        "spork 22 (fee spork) stays active"
    );

    // 4. Restore the default so later cards see a live-chainlock env.
    let o = xtask_regtest("mode", &["full"]);
    assert!(
        o.status.success(),
        "mode full (restore) failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );

    // 5. Leave the env as found: mine one block and wait for its
    //    ChainLock. A spork-mode round trip leaves getbestchainlock
    //    without a result until a new block finalises; the chainlock_live
    //    binary (which precedes this one in the full gate) needs a
    //    chainlocked tip.
    let o = xtask_regtest("mine", &["1"]);
    assert!(
        o.status.success(),
        "regtest mine 1 failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let st = parse_json(&String::from_utf8_lossy(
            &xtask_regtest("status", &[]).stdout,
        ));
        // `status` reports the tip's chainlock as `tip_chainlock` (bool);
        // the raw `getblock` "chainlock" field never appears in this JSON.
        if st
            .get("tip_chainlock")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no chainlock within 60s of mine in full mode (env unhealthy)"
        );
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}
