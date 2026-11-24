//! P4F-1: `draft_send`'s trigger guards (findings 001/003). A NEGATIVE
//! trigger is refused (`Some(n < 0)` — Core disables any negative trigger,
//! tx_verify.cpp:109, so a wrapped u32 would build an unspendable
//! future), and a trigger beyond a year / ten years needs the matching
//! `LongLockOverride` tier — the typed error names the tier needed.
//!
//! Unit paths (fake-free, no network): the guards fire inside
//! `draft_send` before any state is touched. A request that passes ALL
//! guards then deterministically fails at coin selection (`available_sats
//! 0` — the wallet is empty), which proves the guard lifted without any
//! funding or harness.
//!
//! `Core` keeps one process-wide runtime slot, so every test takes the
//! live lock (chainlock_live pattern) and shuts its core down.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};

use rl_core::Chain;
use rl_core::api::{
    Core, CoreConfig, CoreError, CreateWallet, Draft, FutureParams, LongLockOverride, SecretString,
    SendAmount, SendRequest,
};
use rusqlite::Connection;

use crate::core_guard::CoreOnly;

/// Serializes every test here: one `Core` runtime per process. A tokio
/// mutex, not std: the guard is held across `.await` for the whole test.
static LIVE_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

async fn lock() -> tokio::sync::MutexGuard<'static, ()> {
    LIVE_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

fn fresh_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!(
        "rl-futures-triggers-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Start a Core on a fresh temp data dir and create the wallet (locked).
async fn start_wallet(tag: &str) -> (CoreOnly, PathBuf) {
    let dir = fresh_dir(tag);
    let cfg = CoreConfig {
        data_dir: dir.clone(),
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: vec![],
        paranoid: false,
    };
    let core = Core::start(cfg).unwrap_or_else(|e| panic!("Core::start: {e}"));
    core.create_wallet(CreateWallet {
        name: "w".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        passphrase: None,
    })
    .await
    .unwrap_or_else(|e| panic!("create_wallet: {e}"));
    (CoreOnly::new(core), dir)
}

/// Seed spork 22 into the SPV chain store the way the sporks phase would
/// (same seed as tests/send.rs — a bare file suffices: the draft path
/// only queries `sporks`): 25700 = 0x6464 → LOW byte 0x64 = 100 RTM
/// futures fee.
fn seed_spork22(data_dir: &Path) {
    let chain_dir = data_dir.join("regtest");
    std::fs::create_dir_all(&chain_dir)
        .unwrap_or_else(|e| panic!("create {}: {e}", chain_dir.display()));
    let db = chain_dir.join("chain.sqlite");
    let conn = Connection::open(&db).unwrap_or_else(|e| panic!("open {}: {e}", db.display()));
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS sporks (name TEXT PRIMARY KEY, value INTEGER NOT NULL);",
    )
    .unwrap_or_else(|e| panic!("create sporks table: {e}"));
    conn.execute(
        "INSERT OR REPLACE INTO sporks (name, value) VALUES ('10021', 25700)",
        [],
    )
    .unwrap_or_else(|e| panic!("insert spork 22: {e}"));
}

/// `draft_send` a 0.5 RTM future with the given triggers/tier against an
/// EMPTY unlocked wallet. A successful draft is impossible here — the
/// empty wallet makes every guard-passing request fail at coin selection
/// with `InsufficientFunds { available_sats: 0 }` — so the caller asserts
/// on the error kind: the trigger guards fire BEFORE any state is
/// touched, and `InsufficientFunds` proves they all passed.
async fn try_future(
    core: &Core,
    dir: &Path,
    maturity: Option<i32>,
    lock_time: Option<i32>,
    tier: LongLockOverride,
) -> Result<Draft, CoreError> {
    seed_spork22(dir);
    let dest = core.receive_address(None).await;
    core.draft_send(SendRequest {
        to: dest,
        amount: SendAmount::Sats(50_000_000),
        label: None,
        fee_rate_sats_per_vb: None,
        future: Some(FutureParams {
            maturity,
            lock_time,
            long_lock: tier,
            updatable_by_destination: false,
        }),
    })
    .await
}

/// The empty-wallet error a guard-passing request hits (see `try_future`).
fn assert_past_the_guards(e: &CoreError) {
    assert!(
        matches!(
            e,
            CoreError::InsufficientFunds {
                available_sats: 0,
                ..
            }
        ),
        "expected coin selection to fail on the empty wallet, got: {e:?}"
    );
}

#[tokio::test]
async fn negative_maturity_trigger_is_refused() {
    // Finding 003's unit repro: `maturity: Some(-1), lock_time: None`
    // used to build an Ok(draft) with both triggers off.
    let _lock = lock().await;
    let (core, dir) = start_wallet("negmat").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let e = try_future(core.core(), &dir, Some(-1), None, LongLockOverride::None)
        .await
        .unwrap_err();
    assert!(
        matches!(e, CoreError::Other(ref m) if m.contains("maturity is -1")),
        "unexpected error: {e:?}"
    );
    core.stop();
}

#[tokio::test]
async fn negative_lock_time_trigger_is_refused() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("neglock").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    // Wrapped-u32 shape: 2^31 → i32::MIN through the old `as i32` cast.
    let e = try_future(
        core.core(),
        &dir,
        Some(3),
        Some(i32::MIN),
        LongLockOverride::None,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(e, CoreError::Other(ref m) if m.contains("lock_time is")),
        "unexpected error: {e:?}"
    );
    // A negative trigger is still an error when the OTHER trigger is
    // valid (at-least-one-≥0 holds, but the negative one is refused).
    let e = try_future(core.core(), &dir, None, Some(-5), LongLockOverride::None)
        .await
        .unwrap_err();
    assert!(
        matches!(e, CoreError::Other(ref m) if m.contains("lock_time is -5")),
        "unexpected error: {e:?}"
    );
    core.stop();
}

#[tokio::test]
async fn over_one_year_needs_over_one_year() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("oneyear").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    // Exactly one year (31 536 000 s / 262 800 blocks): NO override
    // needed — the tier check passes and the empty wallet stops it at
    // coin selection.
    assert_past_the_guards(
        &try_future(
            core.core(),
            &dir,
            None,
            Some(31_536_000),
            LongLockOverride::None,
        )
        .await
        .unwrap_err(),
    );
    assert_past_the_guards(
        &try_future(
            core.core(),
            &dir,
            Some(262_800),
            None,
            LongLockOverride::None,
        )
        .await
        .unwrap_err(),
    );
    // One second / one block OVER the year: refused, naming the tier.
    let e = try_future(
        core.core(),
        &dir,
        None,
        Some(31_536_001),
        LongLockOverride::None,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            e,
            CoreError::FutureTriggerTooLong {
                needed: LongLockOverride::OverOneYear
            }
        ),
        "unexpected error: {e:?}"
    );
    let e = try_future(
        core.core(),
        &dir,
        Some(262_801),
        None,
        LongLockOverride::None,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            e,
            CoreError::FutureTriggerTooLong {
                needed: LongLockOverride::OverOneYear
            }
        ),
        "unexpected error: {e:?}"
    );
    // The named override lifts the guard (then coin selection fails —
    // the wallet is empty by design).
    assert_past_the_guards(
        &try_future(
            core.core(),
            &dir,
            None,
            Some(31_536_001),
            LongLockOverride::OverOneYear,
        )
        .await
        .unwrap_err(),
    );
    core.stop();
}

#[tokio::test]
async fn over_ten_years_needs_over_ten_years() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("tenyear").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    // Exactly ten years (315 360 000 s / 2 628 000 blocks): the one-year
    // tier suffices — the empty wallet stops it at coin selection.
    assert_past_the_guards(
        &try_future(
            core.core(),
            &dir,
            None,
            Some(315_360_000),
            LongLockOverride::OverOneYear,
        )
        .await
        .unwrap_err(),
    );
    // One second / one block OVER ten years: `OverOneYear` is not
    // enough — the typed error names the tier needed (finding 001's
    // "draft_send refuses >10 years with only OverOneYear").
    let e = try_future(
        core.core(),
        &dir,
        None,
        Some(315_360_001),
        LongLockOverride::OverOneYear,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            e,
            CoreError::FutureTriggerTooLong {
                needed: LongLockOverride::OverTenYears
            }
        ),
        "unexpected error: {e:?}"
    );
    let e = try_future(
        core.core(),
        &dir,
        Some(2_628_001),
        None,
        LongLockOverride::OverOneYear,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            e,
            CoreError::FutureTriggerTooLong {
                needed: LongLockOverride::OverTenYears
            }
        ),
        "unexpected error: {e:?}"
    );
    // The no-tier default refuses ten-year triggers too (named).
    let e = try_future(
        core.core(),
        &dir,
        None,
        Some(315_360_001),
        LongLockOverride::None,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            e,
            CoreError::FutureTriggerTooLong {
                needed: LongLockOverride::OverTenYears
            }
        ),
        "unexpected error: {e:?}"
    );
    // `OverTenYears` lifts the guard (tiers stack: it implies
    // `OverOneYear`).
    assert_past_the_guards(
        &try_future(
            core.core(),
            &dir,
            None,
            Some(315_360_001),
            LongLockOverride::OverTenYears,
        )
        .await
        .unwrap_err(),
    );
    core.stop();
}
