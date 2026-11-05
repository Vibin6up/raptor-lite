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
    AssetSendRequest, Core, CoreConfig, CoreError, CreateWallet, DraftId, FutureParams,
    SecretString, SendRequest,
};
use rl_core::broadcast::P2pBroadcaster;
use rl_core::{Address, Chain, Params};
use rl_primitives::encoding::{Decodable, Decoder};
use rl_primitives::hash::Hash256;
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut};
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
        password: SecretString::new("pw".to_string()),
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
    core.unlock(SecretString::new("pw".to_string()))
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
            amount_sats: 50_000_000,
            label: None,
            fee_rate_sats_per_vb: None,
            future: Some(FutureParams {
                maturity: Some(5),
                lock_time: None,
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

#[tokio::test]
async fn future_without_any_trigger_is_refused() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("futuretrig").await;
    core.unlock(SecretString::new("pw".to_string()))
        .await
        .unwrap();
    seed_spork22(&dir, 25_700);
    let dest = core.receive_address(None).await;
    let e = core
        .draft_send(SendRequest {
            to: dest,
            amount_sats: 50_000_000,
            label: None,
            fee_rate_sats_per_vb: None,
            future: Some(FutureParams {
                maturity: None,
                lock_time: None,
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
    core.unlock(SecretString::new("pw".to_string()))
        .await
        .unwrap();
    seed_spork22(&dir, 25_700);
    let dest = core.receive_address(None).await;
    let e = core
        .draft_send(SendRequest {
            to: dest,
            amount_sats: 50_000_000,
            label: None,
            fee_rate_sats_per_vb: None,
            future: Some(FutureParams {
                maturity: Some(5),
                lock_time: None,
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
    core.unlock(SecretString::new("pw".to_string()))
        .await
        .unwrap();
    let dest = core.receive_address(None).await;
    let e = core
        .draft_send(SendRequest {
            to: dest,
            amount_sats: 50_000_000,
            label: None,
            fee_rate_sats_per_vb: None,
            future: Some(FutureParams {
                maturity: Some(5),
                lock_time: None,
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
    core.unlock(SecretString::new("pw".to_string()))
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
    core.unlock(SecretString::new("pw".to_string()))
        .await
        .unwrap();
    let e = core
        .confirm(DraftId(1), SecretString::new("pw".to_string()))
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
    core.unlock(SecretString::new("pw".to_string()))
        .await
        .unwrap();
    let dest = core.receive_address(None).await;
    let e = core
        .draft_send(SendRequest {
            to: dest,
            amount_sats: 1_000_000,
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
        core.unlock(SecretString::new("pw".to_string()))
            .await
            .unwrap();
        let dest = core.receive_address(None).await;
        let e = core
            .draft_send(SendRequest {
                to: dest,
                amount_sats: amount,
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
    core.unlock(SecretString::new("pw".to_string()))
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
            amount_sats: 546,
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
    core.unlock(SecretString::new("pw".to_string()))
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
            amount_sats: 1_000_000,
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .unwrap_or_else(|e| panic!("draft_send: {e}"));
    let e = core
        .confirm(draft.id, SecretString::new("pw".to_string()))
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
    core.unlock(SecretString::new("pw".to_string()))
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
            amount_sats: 1_000_000,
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
        .confirm(draft.id, SecretString::new("pw".to_string()))
        .await
        .unwrap_err();
    assert!(
        matches!(e, CoreError::Other(ref m) if m.contains("no broadcaster wired")),
        "draft should have survived the failed confirm: {e:?}"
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
    core.unlock(SecretString::new("pw".to_string()))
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
            amount_sats: 1_000_000,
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
        .confirm(draft.id, SecretString::new("pw".to_string()))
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
