//! P3-B3-2 acceptance: draft/confirm + broadcast (api.rs rows 553/558/567).
//! P4-B1-2: the future path — spork-22 special fee, fee split, and the
//! typed refusals (no trigger, unknown spork, destination-updatable).
//!
//! Unit paths (fake-free, no network): asset refusal,
//! unknown draft, insufficient funds, wrong-password-keeps-the-draft,
//! confirm-with-no-broadcaster. One live E2E drives the card's four
//! acceptance steps against the P0-05 regtest env (the test expects the
//! harness up — `cargo xtask regtest up` — and starts it if down).
//!
//! `Core` keeps one process-wide runtime slot, so every test takes the
//! live lock (chainlock_live pattern) and shuts its core down.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rl_core::api::{
    AssetCreateRequest, AssetSendRequest, Core, CoreConfig, CoreError, CreateWallet, DraftId,
    FutureParams, LongLockOverride, OwnerChoice, RestoreSource, RestoreWallet, SecretString,
    SendAmount, SendRequest, TargetChoice,
};
use rl_core::broadcast::P2pBroadcaster;
use rl_core::spv::{RuntimeWatch, WalletWatch};
use rl_core::{Address, Chain, Params};
use rl_primitives::address::{wif_encode, wif_parse};
use rl_primitives::encoding::{Decodable, Decoder};
use rl_primitives::hash::Hash256;
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut};
use rl_wallet::keys::ImportedAccount;
use rl_wallet::ledger::{Ledger, LedgerEvent};
use serde_json::Value;

/// Serializes every test here: one `Core` runtime per process. A tokio
/// mutex, not std: the guard is held across `.await` for the whole test.
static LIVE_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

async fn lock() -> tokio::sync::MutexGuard<'static, ()> {
    LIVE_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

/// `cargo xtask regtest <verb> <args…>` from the worktree root.
fn xtask_regtest(verb: &str, extra: &[&str]) -> Output {
    let mut args = vec!["run", "--package", "xtask", "--", "regtest", verb];
    args.extend_from_slice(extra);
    Command::new("cargo")
        .args(&args)
        .current_dir(repo_root())
        .output()
        .unwrap_or_else(|e| panic!("spawn cargo xtask regtest {verb}: {e}"))
}

/// The env description written by `regtest up` (faucet + nodes + ports).
fn regtest_env() -> Value {
    let p = repo_root().join("tools/regtest/regtest-env.json");
    let raw = std::fs::read_to_string(&p)
        .unwrap_or_else(|e| panic!("read {}: {e} (run `cargo xtask regtest up`)", p.display()));
    serde_json::from_str(&raw).unwrap()
}

fn parse_json(out: &[u8]) -> Value {
    serde_json::from_str::<Value>(&String::from_utf8_lossy(out)).unwrap_or(Value::Null)
}

fn fresh_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!("rl-send-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn hex_decode(s: &str) -> Vec<u8> {
    let s = s.trim();
    assert!(s.len().is_multiple_of(2), "odd hex length: {}", s.len());
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

/// Start a Core on a fresh temp data dir and create the wallet (locked).
async fn start_wallet(tag: &str) -> (Core, PathBuf) {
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
    (core, dir)
}

/// The wallet's ledger file (B1 layout: `<data>/<chain>/wallets/<name>.sqlite`).
fn ledger_path(data_dir: &Path) -> PathBuf {
    data_dir.join("regtest").join("wallets").join("w.sqlite")
}

/// A synthetic funding tx paying `addr` (P2PKH) — feeds the unit tests'
/// ledger without a node.
fn synthetic_funding(addr: &Address, amount_sats: u64) -> RawTx {
    let h160 = match addr {
        Address::P2pkh(h) => *h,
        other => panic!("P2PKH-only test: {other:?}"),
    };
    let mut script = vec![0x76u8, 0xa9, 0x14];
    script.extend_from_slice(h160.as_bytes());
    script.push(0x88);
    script.push(0xac);
    RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: Hash256::ZERO,
                vout: 0,
            },
            script_sig: vec![],
            sequence: 0xFFFFFFFF,
        }],
        outputs: vec![TxOut {
            value: amount_sats,
            script,
        }],
        nlocktime: 0,
        extra_payload: vec![],
    }
}

/// Record `tx` in the wallet ledger as mined at `height` (plus a tip
/// covering it) so coinselect can spend it.
fn feed_ledger(data_dir: &Path, tx: &RawTx, height: u64, block_hash: Hash256) {
    let path = ledger_path(data_dir);
    let mut ledger = Ledger::open(&path, Params::REGTEST)
        .unwrap_or_else(|e| panic!("ledger open {}: {e}", path.display()));
    ledger
        .apply(&LedgerEvent::Mined {
            tx: tx.clone(),
            height,
            block_hash,
        })
        .unwrap_or_else(|e| panic!("apply Mined: {e}"));
    // The mined tip is ahead of any ChainLock right after `mine 1` — the
    // honest report is `chainlocked_height: None` (Confirmed, not Final).
    ledger
        .apply(&LedgerEvent::Tip {
            height,
            pow_verified_through: height,
            chainlocked_height: None,
        })
        .unwrap_or_else(|e| panic!("apply Tip: {e}"));
}

/// Current mempool txids on node 0.
fn mempool_ids() -> Vec<String> {
    let mem = xtask_regtest("rpc", &["0", "getrawmempool"]);
    assert!(
        mem.status.success(),
        "getrawmempool failed:\n{}",
        String::from_utf8_lossy(&mem.stderr)
    );
    parse_json(&mem.stdout)
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|v| v.as_str().map(String::from))
        .collect()
}

/// The `sporks` table row name for the futures fee — must stay equal to
/// `SPORK_SPECIAL_TX_FEE_ID` in crates/rl-core/src/send.rs. Core's
/// `SPORK_22_SPECIAL_TX_FEE = 10021` (src/spork.h:43): the id column is
/// the decimal id, not the ordinal — P4-B1-3 renamed the reader's lookup
/// from `"22"` (which can never match a stored row); this seed carried
/// the old name and made `future_draft_covers_the_special_fee` fail with
/// "spork 22 unknown" (Claude 11-04).
const SPORK_SPECIAL_TX_FEE_ROW: &str = "10021";

/// Seed spork 22 into the SPV chain store the way the sporks phase would
/// (`<data>/<chain>/chain.sqlite`, `sporks` table — the name column is the
/// decimal id): the future-draft path reads the futures fee from there
/// (P4-B1-2). A bare file suffices — the draft reader only queries
/// `sporks`.
fn seed_spork22(data_dir: &Path, value: i64) {
    let chain_dir = data_dir.join("regtest");
    std::fs::create_dir_all(&chain_dir)
        .unwrap_or_else(|e| panic!("create {}: {e}", chain_dir.display()));
    let db = chain_dir.join("chain.sqlite");
    let conn =
        rusqlite::Connection::open(&db).unwrap_or_else(|e| panic!("open {}: {e}", db.display()));
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS sporks (name TEXT PRIMARY KEY, value INTEGER NOT NULL);",
    )
    .unwrap_or_else(|e| panic!("create sporks table: {e}"));
    conn.execute(
        "INSERT OR REPLACE INTO sporks (name, value) VALUES (?1, ?2)",
        rusqlite::params![SPORK_SPECIAL_TX_FEE_ROW, value],
    )
    .unwrap_or_else(|e| panic!("insert spork 22: {e}"));
}

// ---------------------------------------------------------------------------
// unit paths (no network)

#[tokio::test]
async fn future_draft_covers_the_special_fee() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("futurefee").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    // The live spork-22 value (spec 05 §3.5): futures fee 100 RTM.
    seed_spork22(&dir, 25_700);
    let dest = core.receive_address(None).await;
    // 105 RTM in: the target is `payment + fee × COIN` = 0.5 + 100 RTM, so
    // selection must top up past the plain-payment target by exactly the
    // special fee (the miner fee covers the 84-byte payload, P4-B1-1).
    feed_ledger(
        &dir,
        &synthetic_funding(&dest, 105 * 100_000_000),
        100,
        Hash256::of(b"futurefee-block"),
    );
    let d = core
        .draft_send(SendRequest {
            to: dest,
            amount: SendAmount::Sats(50_000_000),
            label: None,
            fee_rate_sats_per_vb: None,
            future: Some(FutureParams {
                maturity: Some(5),
                lock_time: None,
                long_lock: LongLockOverride::None,
                updatable_by_destination: false,
            }),
        })
        .await
        .unwrap_or_else(|e| panic!("future draft: {e}"));
    const COIN: u64 = 100_000_000;
    // The special fee is carried on the draft…
    assert_eq!(d.special_fee_sats, Some(100 * COIN));
    // …and named in a warning (PLAN §6.7: shown above the miner fee).
    assert!(
        d.warnings
            .iter()
            .any(|w| w == "this future costs 100 RTM in network fees on top of the miner fee"),
        "warnings: {:?}",
        d.warnings
    );
    // Fee split (`checkSpecialTxFee`, spec 05 §3.5): `inputs − outputs`
    // covers `fee × COIN` plus the miner fee — nothing else.
    let inputs: u64 = d.inputs.iter().map(|v| v.value_sats.unwrap()).sum();
    let outputs: u64 = d.outputs.iter().map(|v| v.value_sats.unwrap()).sum();
    assert_eq!(inputs - outputs, 100 * COIN + d.miner_fee_sats);
    assert!(d.miner_fee_sats > 0);
    core.shutdown().await;
}

/// P4F-2 (Fable 002): an INACTIVE spork 22 costs 0 RTM — Core's
/// `getFutureFees` returns 0 before decoding (src/future/fee.cpp:14-19),
/// and the network switches the spork OFF by storing a future timestamp
/// (the year-2100 default 4070908800 = 0xF2A52380, which decoded blindly
/// would read as a 128 RTM futures fee). The draft must not pull that
/// extra from the inputs — the miner could never claim it (burned) —
/// and its future payload carries `fee == 0` (the builder takes the fee
/// from the same value, send.rs `FutureParams { fee }`).
#[tokio::test]
async fn inactive_spork_22_means_zero_futures_fee() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("futureoff").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    seed_spork22(&dir, 4_070_908_800);
    let dest = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_funding(&dest, 2 * 100_000_000),
        100,
        Hash256::of(b"futureoff-block"),
    );
    let d = core
        .draft_send(SendRequest {
            to: dest,
            amount: SendAmount::Sats(50_000_000),
            label: None,
            fee_rate_sats_per_vb: None,
            future: Some(FutureParams {
                maturity: Some(5),
                lock_time: None,
                long_lock: LongLockOverride::None,
                updatable_by_destination: false,
            }),
        })
        .await
        .unwrap_or_else(|e| panic!("future draft: {e}"));
    // Core's rule: the special fee is 0 while the spork is inactive…
    assert_eq!(d.special_fee_sats, Some(0));
    // …and nothing beyond the miner fee leaves the inputs (before P4F-2
    // this draft pulled 128 RTM extra for the fee).
    let inputs: u64 = d.inputs.iter().map(|v| v.value_sats.unwrap()).sum();
    let outputs: u64 = d.outputs.iter().map(|v| v.value_sats.unwrap()).sum();
    assert_eq!(inputs - outputs, d.miner_fee_sats);
    core.shutdown().await;
}

#[tokio::test]
async fn future_without_any_trigger_is_refused() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("futuretrig").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    seed_spork22(&dir, 25_700);
    let dest = core.receive_address(None).await;
    let e = core
        .draft_send(SendRequest {
            to: dest,
            amount: SendAmount::Sats(50_000_000),
            label: None,
            fee_rate_sats_per_vb: None,
            future: Some(FutureParams {
                maturity: None,
                lock_time: None,
                long_lock: LongLockOverride::None,
                updatable_by_destination: false,
            }),
        })
        .await
        .unwrap_err();
    assert!(
        matches!(e, CoreError::Other(ref m) if m.contains("unlock trigger")),
        "unexpected error: {e:?}"
    );
    core.shutdown().await;
}

#[tokio::test]
async fn future_updatable_by_destination_is_refused() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("futureupd").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    seed_spork22(&dir, 25_700);
    let dest = core.receive_address(None).await;
    let e = core
        .draft_send(SendRequest {
            to: dest,
            amount: SendAmount::Sats(50_000_000),
            label: None,
            fee_rate_sats_per_vb: None,
            future: Some(FutureParams {
                maturity: Some(5),
                lock_time: None,
                long_lock: LongLockOverride::None,
                updatable_by_destination: true,
            }),
        })
        .await
        .unwrap_err();
    // The v0 builder hardcodes `updatableByDestination = false` (spec 05
    // §3.5): a request for the other value is a typed refusal, never a
    // silent deviation.
    assert!(
        matches!(e, CoreError::Other(ref m) if m.contains("updatable")),
        "unexpected error: {e:?}"
    );
    core.shutdown().await;
}

#[tokio::test]
async fn future_is_refused_when_spork22_is_unknown() {
    // Fresh data dir: no `chain.sqlite` — the sporks phase (PLAN §5.2
    // step 5) has not run, so the futures fee is unknown. The refusal must
    // land BEFORE any state is touched (no draft, no change index).
    let _lock = lock().await;
    let (core, _dir) = start_wallet("futurespork").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let dest = core.receive_address(None).await;
    let e = core
        .draft_send(SendRequest {
            to: dest,
            amount: SendAmount::Sats(50_000_000),
            label: None,
            fee_rate_sats_per_vb: None,
            future: Some(FutureParams {
                maturity: Some(5),
                lock_time: None,
                long_lock: LongLockOverride::None,
                updatable_by_destination: false,
            }),
        })
        .await
        .unwrap_err();
    assert!(
        matches!(e, CoreError::Other(ref m) if m.contains("spork 22")),
        "unexpected error: {e:?}"
    );
    core.shutdown().await;
}

#[tokio::test]
async fn asset_send_is_refused_without_verified_meta() {
    let _lock = lock().await;
    let (core, _dir) = start_wallet("asset").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let dest = core.receive_address(None).await;
    let e = core
        .draft_asset_send(AssetSendRequest {
            to: dest,
            asset_id: "00".repeat(32),
            amount: 1,
            unique_ids: vec![],
            fee_rate_sats_per_vb: None,
        })
        .await
        .unwrap_err();
    // P4-B3-2: the placeholder refusal is the verified-metadata gate —
    // an asset with no resolved row refuses before any state is touched.
    assert!(
        matches!(e, CoreError::Other(ref m) if m.contains("no metadata resolved")),
        "unexpected error: {e:?}"
    );
    core.shutdown().await;
}

#[tokio::test]
async fn unknown_draft_is_refused() {
    let _lock = lock().await;
    let (core, _dir) = start_wallet("unknown").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let e = core
        .confirm(DraftId(1), SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap_err();
    assert!(
        matches!(e, CoreError::UnknownDraft),
        "unexpected error: {e:?}"
    );
    core.shutdown().await;
}

#[tokio::test]
async fn insufficient_funds_is_typed() {
    let _lock = lock().await;
    let (core, _dir) = start_wallet("poor").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let dest = core.receive_address(None).await;
    let e = core
        .draft_send(SendRequest {
            to: dest,
            amount: SendAmount::Sats(1_000_000),
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(
            e,
            CoreError::InsufficientFunds {
                available_sats: 0,
                ..
            }
        ),
        "unexpected error: {e:?}"
    );
    core.shutdown().await;
}

// P3-H9 (Fable F10): Core refuses an output below its dust threshold —
// 546 sats for P2PKH (`GetDustThreshold`, src/policy/policy.cpp:18-33
// @458a069) — so a sub-dust send must be refused before any state is
// touched (no draft stored, no change index persisted), while the
// boundary amount (546) drafts.
#[tokio::test]
async fn sub_dust_amounts_are_refused_before_state() {
    for (amount, label) in [(0u64, "dustzero"), (545, "dust545")] {
        let _lock = lock().await;
        let (core, dir) = start_wallet(label).await;
        core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
            .await
            .unwrap();
        let dest = core.receive_address(None).await;
        let e = core
            .draft_send(SendRequest {
                to: dest,
                amount: SendAmount::Sats(amount),
                label: None,
                fee_rate_sats_per_vb: None,
                future: None,
            })
            .await
            .unwrap_err();
        let want = format!("amount {amount} sats is below the dust threshold (546 sats)");
        assert!(
            matches!(e, CoreError::Other(ref m) if *m == want),
            "unexpected error for {amount}: {e:?}"
        );
        // No change index was persisted: the internal counter setting is
        // absent and no internal (change-chain) address row exists.
        let db_path = dir.join("regtest").join("wallets").join("w.sqlite");
        let conn = rusqlite::Connection::open(&db_path)
            .unwrap_or_else(|e| panic!("open {}: {e}", db_path.display()));
        let counter: Option<String> = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'counter/0/internal'",
                [],
                |r| r.get(0),
            )
            .ok();
        assert_eq!(
            counter, None,
            "internal counter persisted for a refused send: {counter:?}"
        );
        let internal_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM addresses WHERE chain = 1", [], |r| {
                r.get(0)
            })
            .unwrap_or_else(|e| panic!("count internal addresses: {e}"));
        assert_eq!(
            internal_rows, 0,
            "internal (change) address rows persisted for a refused send"
        );
        core.shutdown().await;
    }
}

#[tokio::test]
async fn dust_boundary_amount_drafts() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("dust546").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_funding(&addr, 1_000_000_000),
        100,
        Hash256::of(b"synthetic-block"),
    );
    let dest = core.receive_address(None).await;
    let draft = core
        .draft_send(SendRequest {
            to: dest,
            amount: SendAmount::Sats(546),
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .unwrap_or_else(|e| panic!("draft_send: {e}"));
    assert!(
        draft.outputs.iter().any(|o| o.value_sats == Some(546)),
        "payment output must carry the boundary amount: {:?}",
        draft.outputs
    );
    core.shutdown().await;
}

#[tokio::test]
async fn confirm_requires_a_wired_broadcaster() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("nobcast").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_funding(&addr, 1_000_000_000),
        100,
        Hash256::of(b"synthetic-block"),
    );
    let dest = core.receive_address(None).await;
    let draft = core
        .draft_send(SendRequest {
            to: dest,
            amount: SendAmount::Sats(1_000_000),
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .unwrap_or_else(|e| panic!("draft_send: {e}"));
    let e = core
        .confirm(draft.id, SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap_err();
    assert!(
        matches!(e, CoreError::Other(ref m) if m.contains("no broadcaster wired")),
        "unexpected error: {e:?}"
    );
    core.shutdown().await;
}

#[tokio::test]
async fn wrong_password_keeps_the_draft() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("wrongpw").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_funding(&addr, 1_000_000_000),
        100,
        Hash256::of(b"synthetic-block"),
    );
    let dest = core.receive_address(None).await;
    let draft = core
        .draft_send(SendRequest {
            to: dest,
            amount: SendAmount::Sats(1_000_000),
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .unwrap_or_else(|e| panic!("draft_send: {e}"));
    // Wrong password: typed error, and the draft must survive.
    let e = core
        .confirm(draft.id, SecretString::new("wrong".to_string()))
        .await
        .unwrap_err();
    assert!(
        matches!(e, CoreError::WrongPassword),
        "unexpected error: {e:?}"
    );
    // Retry with the right password: the draft was not consumed — the
    // builder runs and only the missing broadcaster stops it.
    let e = core
        .confirm(draft.id, SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap_err();
    assert!(
        matches!(e, CoreError::Other(ref m) if m.contains("no broadcaster wired")),
        "draft should have survived the failed confirm: {e:?}"
    );
    core.shutdown().await;
}

// ---------------------------------------------------------------------------
// P6-M4b (FINDINGS M4): fee included — the typed amount is the TOTAL sent
// (payment + miner fee); the fee comes out of the recipient's output.
// (Asset sends carry no `SendAmount` at all — `AssetSendRequest::amount`
// is base units — so they cannot request the option; the only path that
// can carry it is `draft_send`, which refuses it together with a future
// wrapper.)

// The exact arithmetic: `inputs − change == total` (the round number
// leaves the wallet), the recipient output carries `total − fee`, and the
// change is `inputs − total`.
#[tokio::test]
async fn fee_included_total_leaves_and_recipient_pays_the_fee() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("feetotal").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_funding(&addr, 2 * 100_000_000),
        100,
        Hash256::of(b"feetotal-block"),
    );
    let dest = core.receive_address(None).await;
    const TOTAL: u64 = 100_000_000; // 1 RTM — a round number for human eyes
    let d = core
        .draft_send(SendRequest {
            to: dest,
            amount: SendAmount::FeeIncluded(TOTAL),
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .unwrap_or_else(|e| panic!("fee-included draft: {e}"));
    let inputs: u64 = d.inputs.iter().map(|v| v.value_sats.unwrap()).sum();
    let fee = d.miner_fee_sats;
    assert!(fee > 0);
    // Change present (the coin overshoots): the typed total is what
    // leaves the wallet…
    assert_eq!(d.change_index, Some(1), "{d:?}");
    let change = d.outputs.last().unwrap().value_sats.unwrap();
    assert_eq!(inputs - change, TOTAL, "the typed total is what leaves");
    // …the recipient gets total − fee (paid out of the recipient output),
    // and the balance holds.
    let payment = d.outputs.first().unwrap().value_sats.unwrap();
    assert_eq!(payment, TOTAL - fee, "{d:?}");
    assert!(payment >= 546, "recipient share below dust: {payment}");
    assert_eq!(change, inputs - TOTAL, "{d:?}");
    assert_eq!(inputs, payment + change + fee);
    // The draft reports all three numbers (recipient, fee, total).
    assert!(
        d.warnings.iter().any(|w| w == &format!(
            "fee included: total {TOTAL} sat = recipient {payment} sat + fee {fee} sat (the fee comes out of the recipient's output)")),
        "warnings: {:?}",
        d.warnings
    );
    core.shutdown().await;
}

// The exact-match case: a coin of exactly the typed total funds it — no
// change output, the fee rides entirely on the recipient output. (The
// same input FAILS a plain send: selection needs total + fee.)
#[tokio::test]
async fn fee_included_exact_match_no_change() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("feeexact").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let addr = core.receive_address(None).await;
    const TOTAL: u64 = 100_000_000;
    feed_ledger(
        &dir,
        &synthetic_funding(&addr, TOTAL),
        100,
        Hash256::of(b"feeexact-block"),
    );
    let dest = core.receive_address(None).await;
    let d = core
        .draft_send(SendRequest {
            to: dest,
            amount: SendAmount::FeeIncluded(TOTAL),
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .unwrap_or_else(|e| panic!("fee-included draft: {e}"));
    assert_eq!(d.outputs.len(), 1, "{d:?}");
    assert_eq!(d.change_index, None, "{d:?}");
    let inputs: u64 = d.inputs.iter().map(|v| v.value_sats.unwrap()).sum();
    assert_eq!(inputs, TOTAL, "{d:?}");
    let payment = d.outputs.first().unwrap().value_sats.unwrap();
    assert_eq!(payment + d.miner_fee_sats, TOTAL, "{d:?}");
    assert!(payment >= 546, "recipient share below dust: {payment}");
    core.shutdown().await;
}

// A recipient share (`total − fee`) below dust is a typed error: the fee
// of even a minimal two-output tx exceeds the headroom of 600 − 546 at
// every legal rate (min relay 1,000 sat/kB), so this is refused at the
// selection outcome, before any state is touched.
#[tokio::test]
async fn fee_included_recipient_share_below_dust_is_refused() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("feedust").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_funding(&addr, 5 * 100_000_000),
        100,
        Hash256::of(b"feedust-block"),
    );
    let dest = core.receive_address(None).await;
    let e = core
        .draft_send(SendRequest {
            to: dest,
            amount: SendAmount::FeeIncluded(600),
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(e, CoreError::Other(ref m) if m.contains("recipient share") && m.contains("below the dust threshold")),
        "unexpected error: {e:?}"
    );
    core.shutdown().await;
}

// Futures refuse the option: the total is payment + MINER fee, and the
// future's special fee (spork 22, `fee × COIN`) would sit on top of it —
// the typed amount could no longer be the total sent.
#[tokio::test]
async fn fee_included_refuses_a_future_wrapper() {
    let _lock = lock().await;
    let (core, _dir) = start_wallet("feefuture").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let dest = core.receive_address(None).await;
    let e = core
        .draft_send(SendRequest {
            to: dest,
            amount: SendAmount::FeeIncluded(1_000_000),
            label: None,
            fee_rate_sats_per_vb: None,
            future: Some(FutureParams {
                maturity: Some(5),
                lock_time: None,
                long_lock: LongLockOverride::None,
                updatable_by_destination: false,
            }),
        })
        .await
        .unwrap_err();
    assert!(
        matches!(e, CoreError::Other(ref m) if m.contains("refuse a future wrapper")),
        "unexpected error: {e:?}"
    );
    core.shutdown().await;
}

#[tokio::test]
async fn fee_included_insufficient_funds_is_typed() {
    let _lock = lock().await;
    let (core, _dir) = start_wallet("feepoor").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let dest = core.receive_address(None).await;
    let e = core
        .draft_send(SendRequest {
            to: dest,
            amount: SendAmount::FeeIncluded(1_000_000),
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(
            e,
            CoreError::InsufficientFunds {
                available_sats: 0,
                ..
            }
        ),
        "unexpected error: {e:?}"
    );
    core.shutdown().await;
}

// ---------------------------------------------------------------------------
// P4-B5-1 (Fable F11): imported keys can spend; sweep moves them all

/// A WIF-only wallet (no HD keychain): restored from a WIF and already
/// unlocked — the F11 shape where `keychain == None` but the imported
/// account is loaded.
async fn start_wif_wallet(tag: &str, wif: &str) -> (Core, PathBuf) {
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
    core.restore_wallet(RestoreWallet {
        name: "w".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        source: RestoreSource::Wif(wif.to_string()),
        birthday: None,
    })
    .await
    .unwrap_or_else(|e| panic!("restore_wallet(wif): {e}"));
    // P6-X77-f1: the fixture stands for a SETTLED wallet — these tests
    // fund it synthetically, never run its first scan, so the flag the
    // restore wrote is cleared here (a settled wallet's marker is what
    // the runtime would have left after settling it).
    settle_first_scan(&dir);
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap_or_else(|e| panic!("unlock: {e}"));
    (core, dir)
}

/// A regtest WIF for a fixed 32-byte key (a test constant, never a real
/// secret — rule 8) and its P2PKH address in the given compression form.
fn imported_key_form(key_byte: u8, compressed: bool) -> (String, Address) {
    let wif = wif_encode(&[key_byte; 32], compressed, &Params::REGTEST);
    let (key, compressed) =
        wif_parse(&wif, &Params::REGTEST).unwrap_or_else(|e| panic!("wif_parse: {e:?}"));
    let mut acc = ImportedAccount::new();
    acc.ingest(&key, compressed)
        .unwrap_or_else(|e| panic!("ingest: {e:?}"));
    let s = acc
        .keys()
        .next()
        .expect("one key")
        .address(&Params::REGTEST)
        .unwrap_or_else(|e| panic!("imported address: {e:?}"));
    let addr =
        Address::parse(&s, &Params::REGTEST).unwrap_or_else(|e| panic!("parse address: {e:?}"));
    (wif, addr)
}

/// The compressed form of the above.
fn imported_key(key_byte: u8) -> (String, Address) {
    imported_key_form(key_byte, true)
}

/// The pinned P2-B2 node capture's `dumpwallet` section
/// (`test-vectors/keys/regtest_derivation.json`) — its master keys are
/// regtest-tagged (`tprv…`/`tpub…`), which `restore_wallet` requires for a
/// regtest wallet (the `hd_counter.txt` vector is mainnet-tagged and is
/// rejected here). Read at runtime so no mnemonic or key material appears
/// in this source file (secret_scan).
fn regtest_dump_section() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../test-vectors/keys/regtest_derivation.json"
    );
    let v: Value = serde_json::from_str(
        &std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}")),
    )
    .unwrap_or_else(|e| panic!("parse {path}: {e}"));
    v.get("dumpwallet")
        .cloned()
        .unwrap_or_else(|| panic!("regtest_derivation.json has no dumpwallet section"))
}

/// A `dumpwallet` file holding an HD section (the pinned regtest node
/// capture — regtest master keys and its counters) plus TWO imported WIF
/// lines: the mixed wallet F11(b) means (an HD wallet that also holds
/// imported keys).
fn mixed_dump_file(dir: &Path, wifs: &[(String, Address)]) -> PathBuf {
    let d = regtest_dump_section();
    // Pull each field out as a real Rust value first: formatting a
    // serde_json `Value` with `{}` would JSON-encode the strings (adding
    // quote characters into the dump file).
    let mnemonic = d["mnemonic_line"]
        .as_str()
        .unwrap_or_else(|| panic!("mnemonic_line missing"));
    let passphrase = d["mnemonic_passphrase_line"]
        .as_str()
        .unwrap_or_else(|| panic!("mnemonic_passphrase_line missing"));
    let seed = d["hd_seed_line"]
        .as_str()
        .unwrap_or_else(|| panic!("hd_seed_line missing"));
    let xprv = d["xprv_master"]
        .as_str()
        .unwrap_or_else(|| panic!("xprv_master missing"));
    let xpub = d["xpub_master"]
        .as_str()
        .unwrap_or_else(|| panic!("xpub_master missing"));
    let ext_counter = d["external_counter"]
        .as_u64()
        .unwrap_or_else(|| panic!("external_counter missing"));
    let int_counter = d["internal_counter"]
        .as_u64()
        .unwrap_or_else(|| panic!("internal_counter missing"));
    let path = dir.join("mixed.dump");
    let (addr_a, addr_b) = (&wifs[0].1, &wifs[1].1);
    let text = format!(
        "# Wallet dump created by Raptoreum Core v2.0.04.01-unk\n\
         # * Created on 2026-10-29T03:05:27Z\n\
         # * Best block at time of backup was 0 (b79e5df07278b9567ada8fc655ffbfa9d3f586dc38da3dd93053686f41caeea0),\n\
         #   mined on 2021-02-26T20:00:00Z\n\
         \n\
         # mnemonic: {mnemonic}\n\
         # mnemonic passphrase: {passphrase}\n\
         \n\
         # HD seed: {seed}\n\
         \n\
         # extended private masterkey: {xprv}\n\
         # extended public masterkey: {xpub}\n\
         \n\
         # external chain counter: {ext_counter}\n\
         # internal chain counter: {int_counter}\n\
         \n\
         {} 2020-09-13T12:26:40Z label=imported%20one # addr={}\n\
         {} 2020-09-14T12:26:40Z label=imported%20two # addr={}\n\
         \n\
         # End of dump\n",
        wifs[0].0,
        addr_a.display(&Params::REGTEST),
        wifs[1].0,
        addr_b.display(&Params::REGTEST),
    );
    std::fs::write(&path, text).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
    path
}

/// Start the mixed wallet from `mixed_dump_file` (already unlocked).
async fn start_mixed_wallet(tag: &str, wifs: &[(String, Address)]) -> (Core, PathBuf) {
    let dir = fresh_dir(tag);
    let dump = mixed_dump_file(&dir, wifs);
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
    core.restore_wallet(RestoreWallet {
        name: "w".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        source: RestoreSource::DumpFile(dump),
        birthday: None,
    })
    .await
    .unwrap_or_else(|e| panic!("restore_wallet(dump): {e}"));
    // P6-X77-f1: settled-wallet fixture — clear the first-scan flag the
    // restore wrote (see `start_wif_wallet`).
    settle_first_scan(&dir);
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap_or_else(|e| panic!("unlock: {e}"));
    (core, dir)
}

/// F11(a): a WIF-only wallet (`keychain == None`, even unlocked) can
/// draft and sign a spend of its imported coin — the old code failed
/// here with `WalletLocked`.
#[tokio::test]
async fn wif_only_wallet_can_send() {
    let _lock = lock().await;
    let (wif, addr) = imported_key(0x2b);
    let (core, dir) = start_wif_wallet("wifsend", &wif).await;
    // A WIF-only wallet's receive falls back to the imported address.
    let rcv = core.receive_address(None).await;
    assert_eq!(rcv, addr, "receive must fall back to the imported address");
    // P4-B5-F1 decision 4: a WIF-only receive returns the SAME imported
    // address every call — no new row, no counter advance (the old code
    // inserted it at a fresh index each time; the 2nd call broke
    // UNIQUE(address)).
    let rcv2 = core.receive_address(None).await;
    assert_eq!(
        rcv2, addr,
        "two WIF-only receives must give the same address"
    );
    feed_ledger(
        &dir,
        &synthetic_funding(&addr, 1_000_000_000),
        100,
        Hash256::of(b"wifsend-block"),
    );
    let draft = core
        .draft_send(SendRequest {
            to: addr.clone(),
            amount: SendAmount::Sats(1_000_000),
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .unwrap_or_else(|e| panic!("draft_send on a WIF-only wallet (F11a): {e}"));
    assert_eq!(
        draft.inputs.len(),
        1,
        "the imported coin must be selectable: {:?}",
        draft.inputs
    );
    assert!(
        draft
            .outputs
            .iter()
            .any(|o| o.value_sats == Some(1_000_000)),
        "payment output must carry the requested amount: {:?}",
        draft.outputs
    );
    // A WIF-only change has no internal chain: it returns to the
    // imported address (PLAN §6.1), so a second output on the same
    // address must exist.
    assert!(
        draft
            .outputs
            .iter()
            .filter(|o| o.address == Some(addr.clone()))
            .count()
            >= 2,
        "payment + change must both sit on the imported address: {:?}",
        draft.outputs
    );
    core.shutdown().await;
}

/// F11(b): an HD wallet that also holds imported keys can spend those
/// coins (the old code said "not owned by any derived key").
#[tokio::test]
async fn mixed_wallet_spends_an_imported_coin() {
    let _lock = lock().await;
    let wifs = vec![imported_key(0x2c), imported_key(0x2d)];
    let (core, dir) = start_mixed_wallet("mixedsend", &wifs).await;
    let addr_a = &wifs[0].1;
    // The restore registered the imported address row (P4-B5-F1) — the
    // ledger's relevance gate sees it without any hand-inserted row —
    // so fund the imported address AND an HD receive address (that coin
    // must stay out of this spend's inputs — selection picks by size).
    let hd_addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_funding(&hd_addr, 300_000_000),
        101,
        Hash256::of(b"mixed-hd-block"),
    );
    feed_ledger(
        &dir,
        &synthetic_funding(addr_a, 1_000_000_000),
        102,
        Hash256::of(b"mixed-imp-block"),
    );
    let draft = core
        .draft_send(SendRequest {
            to: hd_addr,
            amount: SendAmount::Sats(900_000_000),
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .unwrap_or_else(|e| panic!("draft_send of an imported coin (F11b): {e}"));
    // The big imported coin funds the payment (the HD coin is smaller
    // and the largest-first selection leaves it unused).
    assert!(
        draft
            .inputs
            .iter()
            .any(|i| i.address == Some(addr_a.clone())),
        "an imported coin must appear as an input: {:?}",
        draft.inputs
    );
    core.shutdown().await;
}

/// Sweep moves EVERY imported coin into one fresh derived address —
/// offered, never automatic (the draft needs `confirm` to go out).
#[tokio::test]
async fn sweep_moves_all_imported_coins() {
    let _lock = lock().await;
    let wifs = vec![imported_key(0x2e), imported_key(0x2f)];
    let (core, dir) = start_mixed_wallet("sweep", &wifs).await;
    let (addr_a, addr_b) = (&wifs[0].1, &wifs[1].1);
    // The restore registered both imported address rows (P4-B5-F1), so
    // fund them plus an HD coin that must NOT be swept.
    let hd_addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_funding(&hd_addr, 300_000_000),
        101,
        Hash256::of(b"sweep-hd-block"),
    );
    feed_ledger(
        &dir,
        &synthetic_funding(addr_a, 1_000_000_000),
        102,
        Hash256::of(b"sweep-a-block"),
    );
    feed_ledger(
        &dir,
        &synthetic_funding(addr_b, 2_000_000_000),
        103,
        Hash256::of(b"sweep-b-block"),
    );
    let draft = core
        .sweep(false)
        .await
        .unwrap_or_else(|e| panic!("sweep: {e}"));
    // Exactly the two imported coins are inputs — the HD coin stays.
    assert_eq!(
        draft.inputs.len(),
        2,
        "both imported coins must be swept (and only those): {:?}",
        draft.inputs
    );
    let swept: Vec<String> = draft
        .inputs
        .iter()
        .filter_map(|i| i.address.as_ref().map(|a| a.display(&Params::REGTEST)))
        .collect();
    assert_eq!(
        swept,
        [
            addr_a.display(&Params::REGTEST),
            addr_b.display(&Params::REGTEST)
        ],
        "wrong inputs swept: {swept:?}"
    );
    // One payment output on a fresh derived (external) address — no
    // change — carrying total minus the exact-size fee.
    assert_eq!(
        draft.outputs.len(),
        1,
        "a sweep pays exactly one output: {:?}",
        draft.outputs
    );
    let out = &draft.outputs[0];
    assert_eq!(
        out.value_sats,
        Some(3_000_000_000 - draft.miner_fee_sats),
        "output must be total minus the fee: fee={}",
        draft.miner_fee_sats
    );
    let target = out.address.as_ref().expect("a derived target address");
    assert_ne!(target, &hd_addr, "the target must be a FRESH address");
    assert!(
        out.is_ours,
        "the target is one of our own derived addresses"
    );
    // A second sweep into the internal chain reserves a distinct
    // (internal) index — the per-draft reservation works for sweeps too.
    let d2 = core
        .sweep(true)
        .await
        .unwrap_or_else(|e| panic!("sweep --to-internal: {e}"));
    assert_ne!(
        d2.outputs[0].address, draft.outputs[0].address,
        "--to-internal must target the internal chain"
    );
    core.shutdown().await;
}

/// P4F-4 (finding 028): a coin on an UNCOMPRESSED imported key's address
/// (the 65-byte form) is swept — the keymap covers the uncompressed hash,
/// the input spends it, and the compressed-form coin of the sibling key
/// (no balance) stays out.
#[tokio::test]
async fn sweep_sweeps_an_uncompressed_key_coin() {
    let _lock = lock().await;
    // One UNCOMPRESSED key (0x33) and one compressed (0x34); only the
    // uncompressed address is funded.
    let wifs = vec![imported_key_form(0x33, false), imported_key(0x34)];
    let (core, dir) = start_mixed_wallet("sweepp4f4", &wifs).await;
    let (addr_uncomp, addr_comp) = (&wifs[0].1, &wifs[1].1);
    assert_ne!(addr_uncomp, addr_comp, "the two forms must differ");
    let hd_addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_funding(&hd_addr, 300_000_000),
        101,
        Hash256::of(b"sweepp4f4-hd-block"),
    );
    feed_ledger(
        &dir,
        &synthetic_funding(addr_uncomp, 1_000_000_000),
        102,
        Hash256::of(b"sweepp4f4-uncomp-block"),
    );
    let draft = core
        .sweep(false)
        .await
        .unwrap_or_else(|e| panic!("sweep: {e}"));
    // Exactly the uncompressed coin — the HD coin and the (empty)
    // compressed key stay out.
    assert_eq!(
        draft.inputs.len(),
        1,
        "only the uncompressed imported coin is swept: {:?}",
        draft.inputs
    );
    let swept = &draft.inputs[0];
    assert_eq!(
        swept.address.as_ref(),
        Some(addr_uncomp),
        "the input is on the UNCOMPRESSED key's address: {:?}",
        swept
    );
    assert_eq!(
        swept.value_sats,
        Some(1_000_000_000),
        "the input carries the funded amount: {:?}",
        swept
    );
    core.shutdown().await;
}

/// P4F-4 (finding 029): a sweep never takes an exclusion-flagged coin —
/// an ASSET coin on an imported address is left in place, named in the
/// draft's warnings, while the spendable sibling is swept.
#[tokio::test]
async fn sweep_skips_an_asset_coin_and_warns() {
    let _lock = lock().await;
    let wifs = vec![imported_key(0x35), imported_key(0x36)];
    let (core, dir) = start_mixed_wallet("sweepasset", &wifs).await;
    let addr = &wifs[0].1;
    let h160 = match addr {
        Address::P2pkh(h) => *h,
        other => panic!("P2PKH-only test: {other:?}"),
    };
    // Two coins on the imported address: one plain RTM (spendable) and
    // one asset transfer (FLAG_ASSET — never swept as plain RTM).
    feed_ledger(
        &dir,
        &synthetic_funding(addr, 1_000_000_000),
        102,
        Hash256::of(b"sweepasset-block"),
    );
    let transfer = rl_primitives::tx::AssetTransfer {
        asset_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
        is_unique: false,
        unique_id: None,
        amount: 5 * 100_000_000,
    };
    let script = rl_primitives::script::Script::p2pkh_asset_transfer(h160, &transfer)
        .unwrap_or_else(|e| panic!("asset script: {e}"));
    let asset_tx = RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: Hash256::ZERO,
                vout: 0,
            },
            script_sig: vec![],
            sequence: 0xFFFFFFFF,
        }],
        outputs: vec![TxOut {
            value: 0,
            script: script.as_bytes().to_vec(),
        }],
        nlocktime: 0,
        extra_payload: vec![],
    };
    feed_ledger(&dir, &asset_tx, 103, Hash256::of(b"sweepasset-asset-block"));

    let draft = core
        .sweep(false)
        .await
        .unwrap_or_else(|e| panic!("sweep: {e}"));
    // Exactly ONE input — the spendable coin; the asset coin stayed.
    assert_eq!(
        draft.inputs.len(),
        1,
        "only the spendable imported coin is swept: {:?}",
        draft.inputs
    );
    assert_eq!(draft.outputs.len(), 1);
    assert_eq!(
        draft.outputs[0].value_sats,
        Some(1_000_000_000 - draft.miner_fee_sats),
        "output = the single spendable coin minus the fee"
    );
    // The skipped asset coin is named in the draft's warnings.
    let warn = draft
        .warnings
        .iter()
        .find(|w| w.contains("asset"))
        .unwrap_or_else(|| panic!("an asset-skip warning is missing: {:?}", draft.warnings));
    assert!(
        warn.contains(&addr.display(&Params::REGTEST)),
        "the warning must name the coin's address: {warn}"
    );
    core.shutdown().await;
}

/// A WIF-only wallet has no HD account: sweep refuses, explaining why
/// (PLAN §6.1 — offered, and refused where it has nowhere to go).
#[tokio::test]
async fn sweep_refuses_on_a_wif_only_wallet() {
    let _lock = lock().await;
    let (wif, addr) = imported_key(0x30);
    let (core, dir) = start_wif_wallet("sweeppwif", &wif).await;
    // The coin IS ledger-visible (the row the restore wrote — P4-B5-F1) —
    // the refusal must come from the missing HD account, not from an
    // empty ledger.
    feed_ledger(
        &dir,
        &synthetic_funding(&addr, 1_000_000_000),
        100,
        Hash256::of(b"sweepwif-block"),
    );
    let e = core.sweep(false).await.unwrap_err();
    assert!(
        matches!(e, CoreError::Other(ref m) if m.contains("no HD account")),
        "unexpected error: {e:?}"
    );
    core.shutdown().await;
}

/// Locked = the vault is locked (no key source loaded at all). A WIF
/// restore leaves the wallet UNLOCKED (the restore carries the fresh
/// `VaultSecrets`) — so `lock()` first, then sweep must refuse with
/// `WalletLocked`, not the WIF-only message.
#[tokio::test]
async fn sweep_is_locked_when_the_vault_is_locked() {
    let _lock = lock().await;
    let (wif, _addr) = imported_key(0x31);
    let dir = fresh_dir("sweeplk");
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
    core.restore_wallet(RestoreWallet {
        name: "w".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        source: RestoreSource::Wif(wif),
        birthday: None,
    })
    .await
    .unwrap_or_else(|e| panic!("restore_wallet(wif): {e}"));
    // The restore left the vault unlocked; lock it so no key source is
    // loaded at all.
    core.lock().await;
    let e = core.sweep(false).await.unwrap_err();
    assert!(matches!(e, CoreError::WalletLocked), "unexpected: {e:?}");
    core.shutdown().await;
}

/// P4-B5-F1: a LOCKED wallet still watches its imported keys. The in-memory
/// `rt.imported` exists only while the vault is unlocked, so `watch_set`
/// reads the `addresses` rows the restore (and every unlock) wrote under
/// the imported pseudo-account instead — the locked wallet watches the
/// same hash160s the unlocked one does. Without the row read, a restored
/// mixed wallet whose coins were paid to imported keys never saw them.
#[tokio::test]
async fn locked_watch_set_holds_the_imported_hash160s() {
    let _lock = lock().await;
    let wifs = vec![imported_key(0x35), imported_key(0x36)];
    let (core, _dir) = start_mixed_wallet("lockedwatch", &wifs).await;
    let h160 = |a: &Address| match a {
        Address::P2pkh(h) => *h,
        other => panic!("imported key must be P2PKH: {other:?}"),
    };
    let (h0, h1) = (h160(&wifs[0].1), h160(&wifs[1].1));

    // The unlocked side must hold them too (sanity: the set we lock into).
    let open = RuntimeWatch
        .watch()
        .unwrap_or_else(|e| panic!("unlocked watch_set: {e}"));
    assert!(
        open.hash160s.contains(&h0),
        "unlocked watch must hold {h0:?}"
    );
    assert!(
        open.hash160s.contains(&h1),
        "unlocked watch must hold {h1:?}"
    );

    core.lock().await;
    let locked = RuntimeWatch
        .watch()
        .unwrap_or_else(|e| panic!("locked watch_set must build: {e}"));
    assert!(
        locked.hash160s.contains(&h0),
        "locked wallet must watch its first imported hash160"
    );
    assert!(
        locked.hash160s.contains(&h1),
        "locked wallet must watch its second imported hash160"
    );
    core.shutdown().await;
}

/// P4-B5-F1 decision 4: a WIF-only wallet's `receive_address` returns its
/// first imported address, writes no row and advances no counter — so two
/// calls give the SAME address (the old code broke UNIQUE(address) on the
/// second). A restore leaves the wallet unlocked; while locked the API
/// keeps B5-1's loud-fail (pinned by the rl-cli test
/// `import_wif_vector_succeeds_and_unlock_serves_imported_key`).
#[tokio::test]
async fn wif_only_receive_is_stable_and_works_unlocked() {
    let _lock = lock().await;
    let (wif, addr) = imported_key(0x37);
    let (core, _dir) = start_wif_wallet("wifrecv", &wif).await;

    let a = core.receive_address(None).await;
    assert_eq!(a, addr, "first receive must return the imported address");
    let b = core.receive_address(None).await;
    assert_eq!(b, addr, "two WIF-only receives must give the same address");
    core.shutdown().await;
}

/// P4-B5-F1 mutation pin: the row must exist at RESTORE time. A restore
/// activates the wallet WITHOUT `materialize` (activate assigns the
/// in-memory material directly), so the unlock heal never ran here — lock
/// straight after the restore and the only code that could have written
/// the rows is `persist_dump_restore`. Drop that call and this fails.
#[tokio::test]
async fn restore_registers_the_imported_rows_before_any_unlock() {
    let _lock = lock().await;
    let wifs = vec![imported_key(0x3B), imported_key(0x3C)];
    let dir = fresh_dir("preunlock");
    let dump = mixed_dump_file(&dir, &wifs);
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
    core.restore_wallet(RestoreWallet {
        name: "w".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        source: RestoreSource::DumpFile(dump),
        birthday: None,
    })
    .await
    .unwrap_or_else(|e| panic!("restore_wallet(dump): {e}"));
    // No unlock from here on: the unlock-time heal must not be able to
    // cover for a missing restore-time write.
    core.lock().await;

    let h160 = |a: &Address| match a {
        Address::P2pkh(h) => *h,
        other => panic!("imported key must be P2PKH: {other:?}"),
    };
    let (h0, h1) = (h160(&wifs[0].1), h160(&wifs[1].1));
    let ws = RuntimeWatch
        .watch()
        .unwrap_or_else(|e| panic!("watch_set: {e}"));
    assert!(
        ws.hash160s.contains(&h0) && ws.hash160s.contains(&h1),
        "the restore must register the imported rows before any unlock: {:?}",
        ws.hash160s
    );
    core.shutdown().await;
}

// ---------------------------------------------------------------------------
// live E2E — the card's four acceptance steps

/// Brings the harness down on every exit from the live E2E (P4-A2-F2,
/// modelled on `live_regtest.rs`'s `RestoreFullMode`): the test restarts
/// the env (down + up), so it must not leave a FRESH 5-node env running
/// after the test — a red sibling card would then find an env nobody
/// asked for (Claude 11-03 20:2x). On normal completion the down runs
/// directly (a failure there still fails the test); while unwinding it
/// is best-effort.
struct HarnessDown;

impl Drop for HarnessDown {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                xtask_regtest("down", &[]);
            }))
            .is_ok();
            eprintln!(
                "send e2e panicked; regtest down {} (env left as found)",
                if ok { "ok" } else { "FAILED" }
            );
        } else {
            let o = xtask_regtest("down", &[]);
            assert!(
                o.status.success(),
                "regtest down failed:\n{}",
                String::from_utf8_lossy(&o.stderr)
            );
        }
    }
}

#[tokio::test]
async fn regtest_draft_confirm_broadcast_e2e() {
    let _lock = lock().await;

    // Step 1: a FRESH harness. Never reuse a stale env: cross-run mempool
    // residue would break the funding-tx detection below.
    let _ = xtask_regtest("down", &[]);
    let up = xtask_regtest("up", &[]);
    assert!(
        up.status.success(),
        "regtest up failed:\n{}",
        String::from_utf8_lossy(&up.stderr)
    );
    // P4-A2-F2: the test restarted the harness, so it owns it — bring it
    // down on every exit (pass or panic), or every rl-core G0 leaves a
    // 5-node env running for sibling cards.
    let _env_down_on_exit = HarnessDown;
    let env = regtest_env();

    let (core, dir) = start_wallet("e2e").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap_or_else(|e| panic!("unlock: {e}"));

    // Step 2: an address, funded from the faucet, with one block mined.
    let addr = core.receive_address(None).await;
    let addr_str = addr.display(&Params::REGTEST);
    let before = mempool_ids();
    let f = xtask_regtest("fund", &[&addr_str, "1"]);
    assert!(
        f.status.success(),
        "fund failed:\n{}",
        String::from_utf8_lossy(&f.stderr)
    );
    // The funding txid: the one NEW mempool entry after the fund.
    let after = mempool_ids();
    let new: Vec<String> = after
        .iter()
        .filter(|t| !before.contains(t))
        .cloned()
        .collect();
    assert_eq!(
        new.len(),
        1,
        "expected exactly one new mempool tx after funding: before={before:?} after={after:?}"
    );
    let funding_txid = new[0].clone();
    let m = xtask_regtest("mine", &["1"]);
    assert!(
        m.status.success(),
        "mine failed:\n{}",
        String::from_utf8_lossy(&m.stderr)
    );

    // Step 3: feed the funding tx to the ledger (test helper via xtask rpc).
    let raw = xtask_regtest("rpc", &["0", "getrawtransaction", &funding_txid, "true"]);
    assert!(
        raw.status.success(),
        "getrawtransaction failed:\n{}",
        String::from_utf8_lossy(&raw.stderr)
    );
    let txv = parse_json(&raw.stdout);
    let hex = txv["hex"].as_str().expect("funding tx hex");
    let bytes = hex_decode(hex);
    let mut dec = Decoder::new(&bytes);
    let funding: RawTx =
        RawTx::decode(&mut dec).unwrap_or_else(|e| panic!("decode funding tx: {e}"));
    let bh = Hash256::from_display_hex(txv["blockhash"].as_str().expect("blockhash"))
        .unwrap_or_else(|e| panic!("blockhash: {e}"));
    // RTM names the field `height` (not `blockheight`).
    let height = txv["height"].as_u64().expect("height");
    feed_ledger(&dir, &funding, height, bh);

    // Step 4a: draft_send (fee from the default rate; one input selected).
    let dest = core.receive_address(None).await;
    let draft = core
        .draft_send(SendRequest {
            to: dest,
            amount: SendAmount::Sats(1_000_000),
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .unwrap_or_else(|e| panic!("draft_send: {e}"));
    assert!(draft.miner_fee_sats > 0, "zero fee in draft");
    assert_eq!(draft.inputs.len(), 1, "one coin should fund the send");

    // A wrong password must not consume the draft.
    let e = core
        .confirm(draft.id, SecretString::new("wrong".to_string()))
        .await
        .unwrap_err();
    assert!(
        matches!(e, CoreError::WrongPassword),
        "unexpected error: {e:?}"
    );

    // Wire the broadcaster: three smartnodes (senders 1-2, echo listener 3).
    let eps: Vec<(String, u16)> = env["nodes"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|n| n["role"] == "smartnode")
        .take(3)
        .map(|n| {
            (
                "127.0.0.1".to_string(),
                n["p2p_port"].as_u64().unwrap() as u16,
            )
        })
        .collect();
    assert_eq!(
        eps.len(),
        3,
        "the env needs three smartnodes for the broadcast: {env}"
    );
    rl_core::set_broadcaster(std::sync::Arc::new(P2pBroadcaster::from_params(
        &Params::REGTEST,
        eps,
    )))
    .unwrap_or_else(|e| panic!("set_broadcaster: {e}"));

    // Step 4b: confirm → sign → verify → broadcast → txid.
    let txid = core
        .confirm(draft.id, SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap_or_else(|e| panic!("confirm: {e}"));

    // The node's getrawmempool carries the txid (relay from the smartnodes
    // can take a moment — poll briefly).
    let want = txid.to_string();
    let mut seen = false;
    for _ in 0..30 {
        let mem = xtask_regtest("rpc", &["0", "getrawmempool"]);
        let memv = parse_json(&mem.stdout);
        let has = memv
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .any(|t| t.as_str() == Some(want.as_str()));
        if has {
            seen = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    assert!(seen, "mempool never carried the txid {want}");

    // Step 4c: mine one block — the node shows the tx confirmed.
    let m = xtask_regtest("mine", &["1"]);
    assert!(
        m.status.success(),
        "mine failed:\n{}",
        String::from_utf8_lossy(&m.stderr)
    );
    let raw = xtask_regtest("rpc", &["0", "getrawtransaction", &want, "true"]);
    let v = parse_json(&raw.stdout);
    let bh = v["blockhash"].as_str().unwrap_or_default();
    assert!(!bh.is_empty(), "tx not confirmed after mining: {v}");

    core.shutdown().await;
}

/// P4-B5-F1 regtest scenario (the card's acceptance): restore a dumpwallet
/// carrying HD material plus two imported keys, pay both imported
/// addresses, and sync (feed the payments to the ledger). Both coins must
/// be in the balance — WITHOUT any hand-inserted address row: the ledger's
/// relevance gate keeps a coin only for addresses with a row, and the
/// restore itself now writes those rows. Then one send spends one coin
/// and a sweep moves the rest.
#[tokio::test]
async fn regtest_restored_imported_coins_e2e() {
    let _lock = lock().await;

    // A FRESH harness: the funding-tx detection diffs the mempool.
    let _ = xtask_regtest("down", &[]);
    let up = xtask_regtest("up", &[]);
    assert!(
        up.status.success(),
        "regtest up failed:\n{}",
        String::from_utf8_lossy(&up.stderr)
    );
    let _env_down_on_exit = HarnessDown;
    let env = regtest_env();

    // Step 1: restore the mixed wallet (HD + 2 imported keys).
    let wifs = vec![imported_key(0x38), imported_key(0x39)];
    let (core, dir) = start_mixed_wallet("e2eimported", &wifs).await;

    // Step 2: pay each imported address one RTM.
    let mut funding_txids = Vec::new();
    for (i, (_wif, addr)) in wifs.iter().enumerate() {
        let before = mempool_ids();
        let f = xtask_regtest("fund", &[&addr.display(&Params::REGTEST), "1"]);
        assert!(
            f.status.success(),
            "fund {i} failed:\n{}",
            String::from_utf8_lossy(&f.stderr)
        );
        let after = mempool_ids();
        let new: Vec<String> = after
            .iter()
            .filter(|t| !before.contains(t))
            .cloned()
            .collect();
        assert_eq!(
            new.len(),
            1,
            "one new mempool tx per fund: before={before:?} after={after:?}"
        );
        funding_txids.push(new[0].clone());
    }
    let m = xtask_regtest("mine", &["2"]);
    assert!(
        m.status.success(),
        "mine failed:\n{}",
        String::from_utf8_lossy(&m.stderr)
    );

    // Step 3: sync — feed both funding txs to the ledger. NO hand-inserted
    // address rows anywhere in this test: the ledger relevance gate keeps
    // a coin only when its address has a row, and the restore wrote them
    // (P4-B5-F1) — that is exactly what the pre-fix wallet never had.
    for txid in &funding_txids {
        let raw = xtask_regtest("rpc", &["0", "getrawtransaction", txid, "true"]);
        assert!(
            raw.status.success(),
            "getrawtransaction failed:\n{}",
            String::from_utf8_lossy(&raw.stderr)
        );
        let txv = parse_json(&raw.stdout);
        let hex = txv["hex"].as_str().expect("funding tx hex");
        let bytes = hex_decode(hex);
        let mut dec = Decoder::new(&bytes);
        let funding: RawTx =
            RawTx::decode(&mut dec).unwrap_or_else(|e| panic!("decode funding tx: {e}"));
        let bh = Hash256::from_display_hex(txv["blockhash"].as_str().expect("blockhash"))
            .unwrap_or_else(|e| panic!("blockhash: {e}"));
        let height = txv["height"].as_u64().expect("height");
        feed_ledger(&dir, &funding, height, bh);
    }

    // Step 4: BOTH coins are in the balance, on the imported addresses.
    let l = Ledger::open(ledger_path(&dir), Params::REGTEST)
        .unwrap_or_else(|e| panic!("ledger open: {e}"));
    let utxos = l.utxos().unwrap_or_else(|e| panic!("utxos: {e}"));
    let open: Vec<_> = utxos.iter().filter(|u| u.spent_by.is_none()).collect();
    assert_eq!(
        open.len(),
        2,
        "both imported coins must be ledger-visible: {utxos:?}"
    );
    let total: u64 = open.iter().map(|u| u.amount_sat).sum();
    assert_eq!(
        total, 200_000_000,
        "the balance must hold both 1 RTM coins (100_000_000 sats each)"
    );
    for (i, (_wif, addr)) in wifs.iter().enumerate() {
        assert!(
            open.iter()
                .any(|u| u.address == addr.display(&Params::REGTEST)),
            "a coin must sit on imported address {i} {} ({utxos:?})",
            addr.display(&Params::REGTEST)
        );
    }

    // Step 5: one send spends ONE of the coins.
    let dest = imported_key(0x3A).1;
    let draft = core
        .draft_send(SendRequest {
            to: dest,
            amount: SendAmount::Sats(1_000_000),
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .unwrap_or_else(|e| panic!("draft_send: {e}"));
    assert_eq!(
        draft.inputs.len(),
        1,
        "the send must spend exactly one imported coin: {:?}",
        draft.inputs
    );
    // Wire the broadcaster (three smartnodes) and confirm → broadcast.
    let eps: Vec<(String, u16)> = env["nodes"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|n| n["role"] == "smartnode")
        .take(3)
        .map(|n| {
            (
                "127.0.0.1".to_string(),
                n["p2p_port"].as_u64().unwrap() as u16,
            )
        })
        .collect();
    assert_eq!(eps.len(), 3, "the env needs three smartnodes: {env}");
    rl_core::set_broadcaster(std::sync::Arc::new(P2pBroadcaster::from_params(
        &Params::REGTEST,
        eps,
    )))
    .unwrap_or_else(|e| panic!("set_broadcaster: {e}"));
    let send_txid = core
        .confirm(draft.id, SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap_or_else(|e| panic!("confirm send: {e}"));
    let want = send_txid.to_string();
    let mut seen = false;
    for _ in 0..30 {
        let mem = xtask_regtest("rpc", &["0", "getrawmempool"]);
        let memv = parse_json(&mem.stdout);
        if memv
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .any(|t| t.as_str() == Some(want.as_str()))
        {
            seen = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    assert!(seen, "mempool never carried the send txid {want}");
    let m = xtask_regtest("mine", &["1"]);
    assert!(
        m.status.success(),
        "mine failed:\n{}",
        String::from_utf8_lossy(&m.stderr)
    );
    // Feed the spend back so the ledger marks its input spent.
    let raw = xtask_regtest("rpc", &["0", "getrawtransaction", &want, "true"]);
    assert!(
        raw.status.success(),
        "getrawtransaction failed:\n{}",
        String::from_utf8_lossy(&raw.stderr)
    );
    let txv = parse_json(&raw.stdout);
    let hex = txv["hex"].as_str().expect("spend tx hex");
    let bytes = hex_decode(hex);
    let mut dec = Decoder::new(&bytes);
    let spend: RawTx = RawTx::decode(&mut dec).unwrap_or_else(|e| panic!("decode spend tx: {e}"));
    let bh = Hash256::from_display_hex(txv["blockhash"].as_str().expect("blockhash"))
        .unwrap_or_else(|e| panic!("blockhash: {e}"));
    let height = txv["height"].as_u64().expect("height");
    feed_ledger(&dir, &spend, height, bh);

    // Step 6: a sweep moves the rest.
    let sweep = core
        .sweep(false)
        .await
        .unwrap_or_else(|e| panic!("sweep: {e}"));
    assert!(
        !sweep.inputs.is_empty(),
        "the sweep must take the remaining coin(s): {:?}",
        sweep.inputs
    );
    let swept = core
        .confirm(sweep.id, SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap_or_else(|e| panic!("confirm sweep: {e}"));
    let want = swept.to_string();
    let mut seen = false;
    for _ in 0..30 {
        let mem = xtask_regtest("rpc", &["0", "getrawmempool"]);
        let memv = parse_json(&mem.stdout);
        if memv
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .any(|t| t.as_str() == Some(want.as_str()))
        {
            seen = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    assert!(seen, "mempool never carried the sweep txid {want}");
    let m = xtask_regtest("mine", &["1"]);
    assert!(
        m.status.success(),
        "mine failed:\n{}",
        String::from_utf8_lossy(&m.stderr)
    );
    core.shutdown().await;
}

// ---------------------------------------------------------------------------
// P6-V03 (findings 025, 026a, 030): real input sizes for uncompressed
// imported keys, the 100,000-byte standard size limit, the WIF-only asset
// message.

/// A broadcaster that records the signed tx and reports success — the
/// unit tests read the REAL signed transaction (fee and serialized length)
/// without a network.
#[derive(Default)]
struct CaptureBroadcaster(std::sync::Mutex<Vec<RawTx>>);

impl rl_core::broadcast::Broadcaster for CaptureBroadcaster {
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<rl_core::Txid, CoreError>> + Send + 'a>,
    > {
        self.0.lock().unwrap().push(tx.clone());
        let id = tx.txid();
        Box::pin(async move { Ok(id) })
    }
}

/// Wire a fresh capture broadcaster, confirm `draft`, return the signed tx.
async fn confirm_captured(core: &Core, draft: DraftId) -> RawTx {
    let cap = std::sync::Arc::new(CaptureBroadcaster::default());
    rl_core::set_broadcaster(cap.clone()).unwrap_or_else(|e| panic!("set_broadcaster: {e}"));
    core.confirm(draft, SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap_or_else(|e| panic!("confirm: {e}"));
    let txs = cap.0.lock().unwrap();
    assert_eq!(txs.len(), 1, "one broadcast");
    txs[0].clone()
}

/// The serialized length of `tx` (what the node's fee check measures).
fn serialized_len(tx: &RawTx) -> usize {
    use rl_primitives::encoding::{Encodable, Encoder};
    let mut e = Encoder::new();
    tx.encode(&mut e).unwrap();
    e.finish().len()
}

/// The signed tx's miner fee (`inputs − outputs − special fee`) clears the
/// 1 sat/byte relay floor on its REAL serialized length.
fn assert_pays_min_relay(d: &rl_core::api::Draft, tx: &RawTx, special: u64) {
    let inputs: u64 = d.inputs.iter().map(|v| v.value_sats.unwrap()).sum();
    let outputs: u64 = tx.outputs.iter().map(|o| o.value).sum();
    let fee = inputs - outputs - special;
    let len = serialized_len(tx) as u64;
    assert!(
        fee >= len,
        "fee {fee} sat for {len} serialized bytes is below 1 sat/byte (draft size {}, miner fee {})",
        d.size_bytes,
        d.miner_fee_sats
    );
}

/// A synthetic funding tx paying `addr` `n` outputs of `amount_sats`.
fn synthetic_funding_many(addr: &Address, amount_sats: u64, n: usize) -> RawTx {
    let mut tx = synthetic_funding(addr, amount_sats);
    let out = tx.outputs[0].clone();
    tx.outputs = vec![out; n];
    tx
}

fn uncompressed_wif() -> (String, Address) {
    imported_key_form(0x41, false)
}

/// 025: a WIF-only wallet with an UNCOMPRESSED key, a plain send at
/// 1 sat/vB with change: the signed tx's fee ≥ its serialized length (the
/// old 148-byte sizing paid 226 sat for 257-258 bytes).
#[tokio::test]
async fn v03_uncompressed_wif_plain_send_pays_min_relay() {
    let _lock = lock().await;
    let (wif, addr) = uncompressed_wif();
    let (core, dir) = start_wif_wallet("v03plain", &wif).await;
    feed_ledger(
        &dir,
        &synthetic_funding(&addr, 1_000_000_000),
        100,
        Hash256::of(b"v03plain-block"),
    );
    let d = core
        .draft_send(SendRequest {
            to: imported_key(0x42).1,
            amount: SendAmount::Sats(100_000_000),
            label: None,
            fee_rate_sats_per_vb: Some(1),
            future: None,
        })
        .await
        .unwrap_or_else(|e| panic!("draft_send: {e}"));
    assert_eq!(d.outputs.len(), 2, "payment + change: {d:?}");
    assert_eq!(d.size_bytes, 258, "180 + 2 × 34 + 10: {d:?}");
    let tx = confirm_captured(&core, d.id).await;
    assert_pays_min_relay(&d, &tx, 0);
    core.shutdown().await;
}

/// 025: the same for a fee-included send.
#[tokio::test]
async fn v03_uncompressed_wif_fee_included_pays_min_relay() {
    let _lock = lock().await;
    let (wif, addr) = uncompressed_wif();
    let (core, dir) = start_wif_wallet("v03feeinc", &wif).await;
    feed_ledger(
        &dir,
        &synthetic_funding(&addr, 1_000_000_000),
        100,
        Hash256::of(b"v03feeinc-block"),
    );
    let d = core
        .draft_send(SendRequest {
            to: imported_key(0x42).1,
            amount: SendAmount::FeeIncluded(100_000_000),
            label: None,
            fee_rate_sats_per_vb: Some(1),
            future: None,
        })
        .await
        .unwrap_or_else(|e| panic!("draft_send: {e}"));
    assert_eq!(d.outputs.len(), 2, "payment + change: {d:?}");
    let tx = confirm_captured(&core, d.id).await;
    assert_pays_min_relay(&d, &tx, 0);
    // Still exactly the typed total leaves the wallet (must not change).
    let change: u64 = d.change_index.map(|i| tx.outputs[i].value).unwrap_or(0);
    let inputs: u64 = d.inputs.iter().map(|v| v.value_sats.unwrap()).sum();
    assert_eq!(inputs - change, 100_000_000);
    core.shutdown().await;
}

/// 025: the same for a future send (the special fee is burned on top).
#[tokio::test]
async fn v03_uncompressed_wif_future_pays_min_relay() {
    let _lock = lock().await;
    let (wif, addr) = uncompressed_wif();
    let (core, dir) = start_wif_wallet("v03future", &wif).await;
    seed_spork22(&dir, 25_700); // futures fee 100 RTM
    feed_ledger(
        &dir,
        &synthetic_funding(&addr, 105 * 100_000_000),
        100,
        Hash256::of(b"v03future-block"),
    );
    let d = core
        .draft_send(SendRequest {
            to: imported_key(0x42).1,
            amount: SendAmount::Sats(50_000_000),
            label: None,
            fee_rate_sats_per_vb: Some(1),
            future: Some(FutureParams {
                maturity: Some(5),
                lock_time: None,
                long_lock: LongLockOverride::None,
                updatable_by_destination: false,
            }),
        })
        .await
        .unwrap_or_else(|e| panic!("future draft: {e}"));
    assert_eq!(d.special_fee_sats, Some(100 * 100_000_000));
    let tx = confirm_captured(&core, d.id).await;
    assert_pays_min_relay(&d, &tx, 100 * 100_000_000);
    core.shutdown().await;
}

/// 026 (DECIDED: Send all refuses, never sends less than all): 675 coins
/// fit one standard transaction — every coin into one output; the 676th
/// coin pushes it to 100,000 bytes or more — the typed `TxTooLarge`.
#[tokio::test]
async fn v03_send_all_refuses_over_the_size_limit() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("v03max").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_funding_many(&addr, 1_000_000, 675),
        100,
        Hash256::of(b"v03max-block"),
    );
    let max = SendRequest {
        to: imported_key(0x42).1,
        amount: SendAmount::Max,
        label: None,
        fee_rate_sats_per_vb: None,
        future: None,
    };
    let d = core
        .draft_send(max.clone())
        .await
        .unwrap_or_else(|e| panic!("Max under the limit: {e}"));
    assert_eq!(d.inputs.len(), 675, "every coin is spent");
    assert_eq!(d.outputs.len(), 1, "into one output");
    assert!(d.size_bytes < 100_000, "{}", d.size_bytes);
    let out = d.outputs[0].value_sats.unwrap();
    assert_eq!(out + d.miner_fee_sats, 675 * 1_000_000);
    assert!(d.miner_fee_sats >= d.size_bytes as u64);

    // One more coin: 676 inputs no longer fit — refused, never partial.
    feed_ledger(
        &dir,
        &synthetic_funding(&addr, 1_000_001),
        101,
        Hash256::of(b"v03max-block-2"),
    );
    let e = core.draft_send(max).await.unwrap_err();
    assert!(
        matches!(e, CoreError::TxTooLarge { coins: 676 }),
        "unexpected: {e:?}"
    );
    core.shutdown().await;
}

/// 026: a plain send that needs more coins than fit is the typed
/// `TxTooLarge`, not a draft every node rejects.
#[tokio::test]
async fn v03_plain_send_over_the_size_limit_is_typed() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("v03plainbig").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_funding_many(&addr, 100_000_000, 700),
        100,
        Hash256::of(b"v03plainbig-block"),
    );
    for amount in [
        SendAmount::Sats(690 * 100_000_000),
        SendAmount::FeeIncluded(690 * 100_000_000),
    ] {
        let e = core
            .draft_send(SendRequest {
                to: imported_key(0x42).1,
                amount,
                label: None,
                fee_rate_sats_per_vb: None,
                future: None,
            })
            .await
            .unwrap_err();
        assert!(
            matches!(e, CoreError::TxTooLarge { coins } if (676..=700).contains(&coins)),
            "unexpected: {e:?}"
        );
    }
    core.shutdown().await;
}

/// 026: the sweep of imported coins refuses over the limit too.
#[tokio::test]
async fn v03_sweep_refuses_over_the_size_limit() {
    let _lock = lock().await;
    let wifs = vec![imported_key(0x43), imported_key(0x44)];
    let (core, dir) = start_mixed_wallet("v03sweep", &wifs).await;
    feed_ledger(
        &dir,
        &synthetic_funding_many(&wifs[0].1, 1_000_000, 700),
        100,
        Hash256::of(b"v03sweep-block"),
    );
    let e = core.sweep(false).await.unwrap_err();
    assert!(
        matches!(e, CoreError::TxTooLarge { coins: 700 }),
        "unexpected: {e:?}"
    );
    core.shutdown().await;
}

/// 030 item 3: a WIF-only wallet's asset draft says what is true — asset
/// sends need a wallet created from words — not "wallet is locked".
#[tokio::test]
async fn v03_wif_only_asset_send_names_the_real_reason() {
    let _lock = lock().await;
    let (wif, _addr) = imported_key(0x45);
    let (core, dir) = start_wif_wallet("v03wifasset", &wif).await;
    let id = "333333333333333333333333333333333333333333333333333333333333a55e";
    let conn = rusqlite::Connection::open(ledger_path(&dir)).unwrap();
    rl_core::asset_meta::cache_upsert(
        &conn,
        &rl_core::asset_meta::CachedMeta {
            asset_id: id.into(),
            name: "test".into(),
            decimals: Some(4),
            unique: false,
            reference_hash: None,
            source: rl_core::MetaSource::Verified,
        },
    )
    .unwrap();
    drop(conn);
    let e = core
        .draft_asset_send(AssetSendRequest {
            to: imported_key(0x42).1,
            asset_id: id.into(),
            amount: 10_000,
            unique_ids: vec![],
            fee_rate_sats_per_vb: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(e, CoreError::Other(ref m) if m.contains("created from words")),
        "unexpected: {e:?}"
    );
    core.shutdown().await;
}

/// 025 regtest: a WIF-only wallet with an UNCOMPRESSED key sends at
/// 1 sat/vB with change, and a default node accepts the transaction (the
/// old sizing was refused with "min relay fee not met").
#[tokio::test]
async fn regtest_uncompressed_wif_send_at_min_relay_e2e() {
    let _lock = lock().await;
    let _ = xtask_regtest("down", &[]);
    let up = xtask_regtest("up", &[]);
    assert!(
        up.status.success(),
        "regtest up failed:\n{}",
        String::from_utf8_lossy(&up.stderr)
    );
    let _env_down_on_exit = HarnessDown;
    let env = regtest_env();

    let (wif, addr) = imported_key_form(0x46, false);
    let (core, dir) = start_wif_wallet("v03e2e", &wif).await;
    let before = mempool_ids();
    let f = xtask_regtest("fund", &[&addr.display(&Params::REGTEST), "1"]);
    assert!(
        f.status.success(),
        "fund failed:\n{}",
        String::from_utf8_lossy(&f.stderr)
    );
    let new: Vec<String> = mempool_ids()
        .into_iter()
        .filter(|t| !before.contains(t))
        .collect();
    assert_eq!(new.len(), 1, "one new mempool tx after funding: {new:?}");
    let m = xtask_regtest("mine", &["1"]);
    assert!(m.status.success(), "mine failed");
    let raw = xtask_regtest("rpc", &["0", "getrawtransaction", &new[0], "true"]);
    assert!(raw.status.success(), "getrawtransaction failed");
    let txv = parse_json(&raw.stdout);
    let bytes = hex_decode(txv["hex"].as_str().expect("funding tx hex"));
    let funding = RawTx::decode(&mut Decoder::new(&bytes)).unwrap();
    let bh = Hash256::from_display_hex(txv["blockhash"].as_str().expect("blockhash")).unwrap();
    feed_ledger(&dir, &funding, txv["height"].as_u64().expect("height"), bh);

    let d = core
        .draft_send(SendRequest {
            to: imported_key(0x47).1,
            amount: SendAmount::Sats(10_000_000),
            label: None,
            fee_rate_sats_per_vb: Some(1),
            future: None,
        })
        .await
        .unwrap_or_else(|e| panic!("draft_send: {e}"));
    assert_eq!(d.outputs.len(), 2, "payment + change: {d:?}");
    let eps: Vec<(String, u16)> = env["nodes"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|n| n["role"] == "smartnode")
        .take(3)
        .map(|n| {
            (
                "127.0.0.1".to_string(),
                n["p2p_port"].as_u64().unwrap() as u16,
            )
        })
        .collect();
    assert_eq!(eps.len(), 3, "the env needs three smartnodes: {env}");
    rl_core::set_broadcaster(std::sync::Arc::new(P2pBroadcaster::from_params(
        &Params::REGTEST,
        eps,
    )))
    .unwrap_or_else(|e| panic!("set_broadcaster: {e}"));
    let txid = core
        .confirm(d.id, SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap_or_else(|e| panic!("confirm: {e}"));
    let want = txid.to_string();
    let mut seen = false;
    for _ in 0..30 {
        if mempool_ids().contains(&want) {
            seen = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    assert!(seen, "the node never accepted the 1 sat/vB send {want}");
    core.shutdown().await;
}

/// P6-X78: refuses the first send the way two peers' rejects do
/// (`BroadcastRejected`, nothing reached a node), then hands every later
/// send to the real P2P broadcaster.
struct RefuseFirst {
    inner: P2pBroadcaster,
    refused: std::sync::atomic::AtomicBool,
}

impl rl_core::broadcast::Broadcaster for RefuseFirst {
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<rl_primitives::tx::Txid, CoreError>>
                + Send
                + 'a,
        >,
    > {
        if !self.refused.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return Box::pin(async {
                Err(CoreError::BroadcastRejected {
                    reason: "tx: bad-txns-in-belowout".into(),
                    fee: false,
                })
            });
        }
        rl_core::broadcast::Broadcaster::broadcast(&self.inner, tx)
    }
}

/// Fund `addr` with `rtm` whole RTM from the harness, mine it, and feed
/// the mined funding tx to the wallet's ledger.
fn fund_mine_feed(dir: &Path, addr: &Address, rtm: &str) {
    let before = mempool_ids();
    let f = xtask_regtest("fund", &[&addr.display(&Params::REGTEST), rtm]);
    assert!(
        f.status.success(),
        "fund failed:\n{}",
        String::from_utf8_lossy(&f.stderr)
    );
    let new: Vec<String> = mempool_ids()
        .into_iter()
        .filter(|t| !before.contains(t))
        .collect();
    assert_eq!(new.len(), 1, "one new mempool tx after funding: {new:?}");
    let m = xtask_regtest("mine", &["1"]);
    assert!(m.status.success(), "mine failed");
    let raw = xtask_regtest("rpc", &["0", "getrawtransaction", &new[0], "true"]);
    assert!(raw.status.success(), "getrawtransaction failed");
    let txv = parse_json(&raw.stdout);
    let bytes = hex_decode(txv["hex"].as_str().expect("funding tx hex"));
    let funding = RawTx::decode(&mut Decoder::new(&bytes)).unwrap();
    let bh = Hash256::from_display_hex(txv["blockhash"].as_str().expect("blockhash")).unwrap();
    feed_ledger(dir, &funding, txv["height"].as_u64().expect("height"), bh);
}

/// P6-X78 regtest: a send two peers refused, then a larger coin arrives;
/// the retry spends the refused send's coin (the free pick would take the
/// larger coin alone), the review sheet says only one can go through, and
/// a real node accepts and mines it.
#[tokio::test]
async fn regtest_x78_a_retry_after_a_refusal_spends_its_coin_e2e() {
    let _lock = lock().await;
    let _ = xtask_regtest("down", &[]);
    let up = xtask_regtest("up", &[]);
    assert!(
        up.status.success(),
        "regtest up failed:\n{}",
        String::from_utf8_lossy(&up.stderr)
    );
    let _env_down_on_exit = HarnessDown;
    let env = regtest_env();
    let pw = || SecretString::new("Kp4!zW9#mQ2x".to_string());

    let (core, dir) = start_wallet("x78e2e").await;
    let addr = core.receive_address(None).await;
    fund_mine_feed(&dir, &addr, "1");
    let eps: Vec<(String, u16)> = env["nodes"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|n| n["role"] == "smartnode")
        .take(3)
        .map(|n| {
            (
                "127.0.0.1".to_string(),
                n["p2p_port"].as_u64().unwrap() as u16,
            )
        })
        .collect();
    assert_eq!(eps.len(), 3, "the env needs three smartnodes: {env}");
    rl_core::set_broadcaster(std::sync::Arc::new(rl_core::RecordingBroadcaster::new(
        std::sync::Arc::new(RefuseFirst {
            inner: P2pBroadcaster::from_params(&Params::REGTEST, eps),
            refused: std::sync::atomic::AtomicBool::new(false),
        }),
    )))
    .unwrap_or_else(|e| panic!("set_broadcaster: {e}"));
    let send = |sats: u64| SendRequest {
        to: imported_key(0x48).1,
        amount: SendAmount::Sats(sats),
        label: None,
        fee_rate_sats_per_vb: Some(1),
        future: None,
    };

    let d1 = core
        .draft_send(send(50_000_000))
        .await
        .unwrap_or_else(|e| panic!("draft 1: {e}"));
    let refused_in = d1.inputs[0].value_sats;
    assert_eq!(refused_in, Some(100_000_000), "{d1:?}");
    let e = core.confirm(d1.id, pw()).await.unwrap_err();
    assert!(matches!(&e, CoreError::BroadcastRejected { .. }), "{e:?}");

    fund_mine_feed(&dir, &addr, "5");
    let d2 = core
        .draft_send(send(50_000_000))
        .await
        .unwrap_or_else(|e| panic!("draft 2: {e}"));
    assert!(
        d2.inputs.iter().any(|i| i.value_sats == refused_in),
        "the retry spends the refused send's coin: {d2:?}"
    );
    assert!(
        d2.warnings.iter().any(|w| w
            == "This send spends a coin of a send the network refused, so only one of the two can ever go through"),
        "{d2:?}"
    );
    let txid = core
        .confirm(d2.id, pw())
        .await
        .unwrap_or_else(|e| panic!("confirm 2: {e}"));
    let want = txid.to_string();
    let mut seen = false;
    for _ in 0..30 {
        if mempool_ids().contains(&want) {
            seen = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    assert!(seen, "the node never accepted the retry {want}");
    let m = xtask_regtest("mine", &["1"]);
    assert!(m.status.success(), "mine failed");
    let raw = xtask_regtest("rpc", &["0", "getrawtransaction", &want, "true"]);
    assert!(raw.status.success(), "getrawtransaction failed");
    let txv = parse_json(&raw.stdout);
    assert!(
        txv["blockhash"].as_str().is_some(),
        "the retry is mined: {txv}"
    );
    core.shutdown().await;
}

// ---------------------------------------------------------------------------
// P6-X77-f1 (X77 Fable review C1-C4): the first-scan send block reads a
// SAVED per-wallet settings flag, not the live sync line. The flag is set
// at restore / key import and cleared at the one place the runtime
// declares the scan settled; no key (created or older wallets) is allowed,
// an unreadable value is refused.
//
// `send` is a private module, so the key is carried as a literal here — it
// must stay equal to `FIRST_SCAN_PENDING_KEY` in crates/rl-core/src/send.rs
// (same pattern as `SPORK_SPECIAL_TX_FEE_ROW` above).
const FIRST_SCAN_PENDING_KEY: &str = "first_scan_pending";

/// Set (or clear, with `"0"`) the saved first-scan-pending flag.
fn set_first_scan_flag(data_dir: &Path, value: &str) {
    let db =
        rl_store::WalletDb::open(ledger_path(data_dir)).unwrap_or_else(|e| panic!("open db: {e}"));
    db.settings_set(FIRST_SCAN_PENDING_KEY, value)
        .unwrap_or_else(|e| panic!("settings_set: {e}"));
}

/// Read the saved first-scan-pending flag (`None` = absent key).
fn read_first_scan_flag(data_dir: &Path) -> Option<String> {
    let db =
        rl_store::WalletDb::open(ledger_path(data_dir)).unwrap_or_else(|e| panic!("open db: {e}"));
    db.settings_get(FIRST_SCAN_PENDING_KEY)
        .unwrap_or_else(|e| panic!("settings_get: {e}"))
}

/// Fixture for the pre-existing restore-then-send tests below: a restored
/// wallet treated as ALREADY SETTLED (its first scan ran long ago) —
/// clears the flag the restore entry point sets.
fn settle_first_scan(data_dir: &Path) {
    set_first_scan_flag(data_dir, "0");
}

/// A broadcaster that refuses every broadcast for its fee (wire code 0x42
/// shape: `fee: true`) — what the network does when a send's fee is too
/// low, and what `note_refusal` remembers for one `redraft_at_priority`.
struct RefuseFee;

impl rl_core::broadcast::Broadcaster for RefuseFee {
    fn broadcast<'a>(
        &'a self,
        _tx: &'a RawTx,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<rl_primitives::tx::Txid, CoreError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async {
            Err(CoreError::BroadcastRejected {
                reason: "tx: min relay fee not met".into(),
                fee: true,
            })
        })
    }
}

fn send_request(to: &Address, amount: u64) -> SendRequest {
    SendRequest {
        to: to.clone(),
        amount: SendAmount::Sats(amount),
        label: None,
        fee_rate_sats_per_vb: None,
        future: None,
    }
}

/// C1/C2, Sats and Max: with the flag set, both drafts are refused with
/// `FirstScanPending`; with it clear (and the wallet funded) both draft.
#[tokio::test]
async fn first_scan_flag_refuses_send_sats_and_max_until_cleared() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("f1sats").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_funding(&addr, 1_000_000_000),
        100,
        Hash256::of(b"f1sats-block"),
    );
    let dest = core.receive_address(None).await;

    // Flag set: both refusals, before any state is touched.
    set_first_scan_flag(&dir, "1");
    let e = core
        .draft_send(send_request(&dest, 1_000_000))
        .await
        .unwrap_err();
    assert!(
        matches!(e, CoreError::FirstScanPending),
        "Sats must wait for the first scan: {e:?}"
    );
    let e = core
        .draft_send(SendRequest {
            to: dest.clone(),
            amount: SendAmount::Max,
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(e, CoreError::FirstScanPending),
        "Max must wait for the first scan: {e:?}"
    );

    // Cleared: both draft.
    settle_first_scan(&dir);
    let d = core
        .draft_send(send_request(&dest, 1_000_000))
        .await
        .unwrap_or_else(|e| panic!("Sats drafts once the flag is clear: {e}"));
    assert_eq!(d.outputs.len(), 2, "payment + change: {d:?}");
    let m = core
        .draft_send(SendRequest {
            to: dest.clone(),
            amount: SendAmount::Max,
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .unwrap_or_else(|e| panic!("Max drafts once the flag is clear: {e}"));
    assert_eq!(m.outputs.len(), 1, "Max leaves no change: {m:?}");
    core.shutdown().await;
}

/// C1, the restore entry point: a restored wallet (key import arm) gets
/// the flag with its scan-from write, so a send is refused until the flag
/// is cleared — no sync involved at all (a CLI one-shot never syncs).
#[tokio::test]
async fn restore_sets_the_flag_and_a_send_waits_for_it() {
    let _lock = lock().await;
    let (wif, addr) = imported_key(0x71);
    let dir = fresh_dir("f1restore");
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
    core.restore_wallet(RestoreWallet {
        name: "w".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        source: RestoreSource::Wif(wif.to_string()),
        birthday: None,
    })
    .await
    .unwrap_or_else(|e| panic!("restore_wallet(wif): {e}"));
    // The restore's own write: the flag is set in the same wallet file.
    assert_eq!(
        read_first_scan_flag(&dir).as_deref(),
        Some("1"),
        "the restore sets the first-scan-pending flag"
    );
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    feed_ledger(
        &dir,
        &synthetic_funding(&addr, 1_000_000_000),
        100,
        Hash256::of(b"f1restore-block"),
    );
    let dest = imported_key(0x72).1;
    let e = core
        .draft_send(send_request(&dest, 1_000_000))
        .await
        .unwrap_err();
    assert!(
        matches!(e, CoreError::FirstScanPending),
        "the send waits for the restored wallet's first scan: {e:?}"
    );
    settle_first_scan(&dir);
    let d = core
        .draft_send(send_request(&dest, 1_000_000))
        .await
        .unwrap_or_else(|e| panic!("allowed once the flag is clear: {e}"));
    assert_eq!(d.outputs.len(), 2);
    core.shutdown().await;
}

/// The flag survives a restart: a second Core on the same data dir still
/// sees it (the row is plain settings storage, nothing in process memory).
#[tokio::test]
async fn first_scan_flag_survives_a_restart() {
    let _lock = lock().await;
    let (wif, _addr) = imported_key(0x73);
    let dir = fresh_dir("f1restart");
    let cfg = CoreConfig {
        data_dir: dir.clone(),
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: vec![],
        paranoid: false,
    };
    let core = Core::start(cfg.clone()).unwrap_or_else(|e| panic!("Core::start: {e}"));
    core.restore_wallet(RestoreWallet {
        name: "w".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        source: RestoreSource::Wif(wif.to_string()),
        birthday: None,
    })
    .await
    .unwrap_or_else(|e| panic!("restore_wallet(wif): {e}"));
    assert_eq!(read_first_scan_flag(&dir).as_deref(), Some("1"));
    core.shutdown().await;

    // Restart on the same dir: the flag is still there.
    let core = Core::start(cfg.clone()).unwrap_or_else(|e| panic!("Core::start (restart): {e}"));
    assert_eq!(
        read_first_scan_flag(&dir).as_deref(),
        Some("1"),
        "the flag survives the restart"
    );
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let dest = imported_key(0x74).1;
    let e = core
        .draft_send(send_request(&dest, 1_000_000))
        .await
        .unwrap_err();
    assert!(
        matches!(e, CoreError::FirstScanPending),
        "the restarted wallet still waits for its first scan: {e:?}"
    );
    core.shutdown().await;
}

/// C1, the paused first scan: while the scan is paused the settled point
/// never fires, so the flag stays set and the send stays refused even
/// though the live line can read settled (a plain Core has no live side —
/// its sync row reads `0/0`, the settled shape the old live-line check
/// took for "done").
#[tokio::test]
async fn a_paused_first_scan_stays_refused() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("f1paused").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_funding(&addr, 1_000_000_000),
        100,
        Hash256::of(b"f1paused-block"),
    );
    // The first scan is running (flag from a restore) AND paused: the
    // settled point cannot fire, so the flag cannot clear.
    set_first_scan_flag(&dir, "1");
    let pause = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    rl_spv::scan::scanner::set_scan_pause(Some(std::sync::Arc::clone(&pause)));
    let dest = core.receive_address(None).await;
    let e = core
        .draft_send(send_request(&dest, 1_000_000))
        .await
        .unwrap_err();
    assert!(
        matches!(e, CoreError::FirstScanPending),
        "a paused first scan keeps refusing: {e:?}"
    );
    // Process-wide token: never leak it into the other tests.
    pause.store(false, std::sync::atomic::Ordering::SeqCst);
    rl_spv::scan::scanner::set_scan_pause(None);
    core.shutdown().await;
}

/// C4: the redraft guard runs BEFORE the single-use refusal is taken —
/// a refused redraft leaves the remembered entry for a later attempt.
#[tokio::test]
async fn first_scan_flag_refuses_the_redraft_without_consuming_the_entry() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("f1redraft").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_funding(&addr, 1_000_000_000),
        100,
        Hash256::of(b"f1redraft-block"),
    );
    let dest = core.receive_address(None).await;
    rl_core::set_broadcaster(std::sync::Arc::new(RefuseFee))
        .unwrap_or_else(|e| panic!("set_broadcaster: {e}"));
    let draft = core
        .draft_send(send_request(&dest, 50_000_000))
        .await
        .unwrap_or_else(|e| panic!("draft: {e}"));
    // The network refuses it for its fee: the refusal is remembered for
    // ONE redraft at priority.
    let refused = core
        .confirm(draft.id, SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap_err();
    assert!(
        matches!(refused, CoreError::BroadcastRejected { fee: true, .. }),
        "the broadcast is refused for its fee: {refused:?}"
    );
    // Flag set: the redraft is refused BEFORE the entry is taken.
    set_first_scan_flag(&dir, "1");
    let e = core.redraft_at_priority(draft.id).await.unwrap_err();
    assert!(
        matches!(e, CoreError::FirstScanPending),
        "the redraft waits for the first scan: {e:?}"
    );
    // Cleared: the SAME entry is still remembered (the refused attempt
    // did not consume it) and the re-draft runs.
    settle_first_scan(&dir);
    let again = core
        .redraft_at_priority(draft.id)
        .await
        .unwrap_or_else(|e| panic!("the entry survived the refused redraft: {e}"));
    assert_ne!(again.id, draft.id, "a fresh draft id: {again:?}");
    assert_eq!(again.outputs.len(), 2, "same payment + change: {again:?}");
    core.shutdown().await;
}

/// C3: `sweep_imported` carries the guard — with the flag set the sweep
/// of an imported coin is refused; cleared, it drafts.
#[tokio::test]
async fn first_scan_flag_refuses_the_imported_sweep() {
    let _lock = lock().await;
    let wifs = vec![imported_key(0x75), imported_key(0x76)];
    let (core, dir) = start_mixed_wallet("f1sweep", &wifs).await;
    let addr = &wifs[0].1;
    feed_ledger(
        &dir,
        &synthetic_funding(addr, 1_000_000_000),
        101,
        Hash256::of(b"f1sweep-block"),
    );
    set_first_scan_flag(&dir, "1");
    let e = core.sweep(false).await.unwrap_err();
    assert!(
        matches!(e, CoreError::FirstScanPending),
        "the sweep waits for the first scan: {e:?}"
    );
    settle_first_scan(&dir);
    let d = core
        .sweep(false)
        .await
        .unwrap_or_else(|e| panic!("the sweep drafts once the flag is clear: {e}"));
    assert_eq!(d.inputs.len(), 1, "the imported coin is swept: {d:?}");
    core.shutdown().await;
}

/// C3: `sweep_one_dust` carries the guard too.
#[tokio::test]
async fn first_scan_flag_refuses_the_dust_sweep() {
    let _lock = lock().await;
    let wifs = vec![imported_key(0x77), imported_key(0x78)];
    let (core, dir) = start_mixed_wallet("f1dust", &wifs).await;
    let addr = &wifs[0].1;
    // A small coin on the imported address — the dust-sweep candidate.
    let dust = synthetic_funding(addr, 2_000);
    feed_ledger(&dir, &dust, 102, Hash256::of(b"f1dust-block"));
    set_first_scan_flag(&dir, "1");
    let e = core.sweep_dust(dust.txid(), 0, true).await.unwrap_err();
    assert!(
        matches!(e, CoreError::FirstScanPending),
        "the dust sweep waits for the first scan: {e:?}"
    );
    settle_first_scan(&dir);
    let d = core
        .sweep_dust(dust.txid(), 0, true)
        .await
        .unwrap_or_else(|e| panic!("the dust sweep drafts once the flag is clear: {e}"));
    assert_eq!(d.inputs.len(), 1, "the dust coin is swept: {d:?}");
    core.shutdown().await;
}

/// C3: `draft_asset_send` carries the guard BEFORE the verified-metadata
/// gate (a first scan can still change which asset coins exist).
#[tokio::test]
async fn first_scan_flag_refuses_the_asset_send() {
    let _lock = lock().await;
    let (wif, addr) = imported_key(0x79);
    let (core, dir) = start_wif_wallet("f1asset", &wif).await;
    let h160 = match addr {
        Address::P2pkh(h) => h,
        other => panic!("P2PKH-only test: {other:?}"),
    };
    // Verified metadata for the asset the coin carries.
    let id = "555555555555555555555555555555555555555555555555555555555555a55e";
    {
        let conn = rusqlite::Connection::open(ledger_path(&dir)).unwrap();
        rl_core::asset_meta::cache_upsert(
            &conn,
            &rl_core::asset_meta::CachedMeta {
                asset_id: id.into(),
                name: "test".into(),
                decimals: Some(4),
                unique: false,
                reference_hash: None,
                source: rl_core::MetaSource::Verified,
            },
        )
        .unwrap();
    }
    let transfer = rl_primitives::tx::AssetTransfer {
        asset_id: id.into(),
        is_unique: false,
        unique_id: None,
        amount: 1_000_000_000,
    };
    let script = rl_primitives::script::Script::p2pkh_asset_transfer(h160, &transfer)
        .unwrap_or_else(|e| panic!("asset script: {e}"));
    let asset_tx = RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: Hash256::ZERO,
                vout: 0,
            },
            script_sig: vec![],
            sequence: 0xFFFFFFFF,
        }],
        outputs: vec![TxOut {
            value: 0,
            script: script.as_bytes().to_vec(),
        }],
        nlocktime: 0,
        extra_payload: vec![],
    };
    feed_ledger(&dir, &asset_tx, 103, Hash256::of(b"f1asset-block"));
    // RTM for the fee.
    feed_ledger(
        &dir,
        &synthetic_funding(&addr, 1_000_000_000),
        104,
        Hash256::of(b"f1asset-rtm-block"),
    );
    let req = AssetSendRequest {
        to: imported_key(0x7a).1,
        asset_id: id.into(),
        amount: 500_000_000,
        unique_ids: vec![],
        fee_rate_sats_per_vb: None,
    };
    // Flag set: refused before the metadata gate.
    set_first_scan_flag(&dir, "1");
    let e = core.draft_asset_send(req.clone()).await.unwrap_err();
    assert!(
        matches!(e, CoreError::FirstScanPending),
        "the asset send waits for the first scan: {e:?}"
    );
    // Cleared: the guard is off — whatever the metadata/selection says
    // next, it is no longer FirstScanPending.
    settle_first_scan(&dir);
    let e = core.draft_asset_send(req.clone()).await;
    assert!(
        !matches!(e, Err(CoreError::FirstScanPending)),
        "the cleared flag lifts the refusal: {e:?}"
    );
    core.shutdown().await;
}

/// P6-AS4 landed on main at this card's merge: its one create (and mint)
/// entry point carries the same saved-flag guard as the other spend entry
/// points — refused while the flag is set, released once it is cleared.
#[tokio::test]
async fn first_scan_flag_refuses_the_asset_create() {
    let _lock = lock().await;
    let (wif, addr) = imported_key(0x7b);
    let (core, dir) = start_wif_wallet("f1create", &wif).await;
    // RTM for the spork-22 fee and the miner fee.
    feed_ledger(
        &dir,
        &synthetic_funding(&addr, 5_000_000_000),
        103,
        Hash256::of(b"f1create-block"),
    );
    let req = AssetCreateRequest {
        name: "TEST".to_string(),
        decimals: 2,
        amount_per_mint: 1_000,
        max_mints: 10,
        updatable: false,
        reference_hash: String::new(),
        owner: OwnerChoice::New,
        target: TargetChoice::SameAsOwner,
    };
    // Flag set: refused before any selection or fee work.
    set_first_scan_flag(&dir, "1");
    let e = core.draft_asset_create(req.clone()).await.unwrap_err();
    assert!(
        matches!(e, CoreError::FirstScanPending),
        "the create waits for the first scan: {e:?}"
    );
    // Cleared: the guard is off — whatever selection says next, it is no
    // longer FirstScanPending.
    settle_first_scan(&dir);
    let e = core.draft_asset_create(req.clone()).await;
    assert!(
        !matches!(e, Err(CoreError::FirstScanPending)),
        "the cleared flag lifts the refusal: {e:?}"
    );
    core.shutdown().await;
}
