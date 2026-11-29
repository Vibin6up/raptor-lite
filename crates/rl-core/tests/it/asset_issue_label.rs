//! P6-AS8 acceptance: activity labels for asset create (type 8) and mint
//! (type 10).
//!
//! `TxSummary.issue` is filled from the tx's raw bytes the same way
//! `consolidation` is: raw `03 00 08 00` (version 3, type 8) decodes the
//! `NewAssetTx` payload → `IssueKind::Created { name }`; `03 00 0a 00`
//! (type 10) decodes `MintAssetTx` → `IssueKind::Minted { asset_id }`. A
//! decode error → `None` (the row stays as today; never a panic on chain
//! data). `Core::tx_detail` carries the same kind plus the special fee
//! (fee × COIN), so the detail's fee line shows it as it already does for
//! futures.
//!
//! The PAYLOADS are the regtest vectors in
//! `crates/rl-primitives/tests/vectors/` (the real create/mint pair the
//! A6 e2e captured) — byte for byte. The inputs/outputs are OUR wallet's
//! (a synthetic funding + an envelope spending it): the ledger records
//! only wallet-relevant txs (PLAN §6.3), and the vectors' owner is a
//! throwaway e2e key that is not recoverable — the envelope keeps the
//! asserted wire format intact while making the tx tracked.
//!
//! `Core` keeps one process-wide runtime slot, so every test takes the
//! live lock (chainlock_live pattern) and shuts its core down.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use rl_core::api::{Core, CoreConfig, CreateWallet, HistoryQuery, IssueKind, SecretString};
use rl_core::{Address, Chain, Params};
use rl_primitives::encoding::{Decodable, Decoder};
use rl_primitives::hash::Hash256;
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_wallet::ledger::{Ledger, LedgerEvent};

use crate::core_guard::CoreOnly;

/// The creating tx's id (the mint vector's assetId — the create vector's
/// txid; both vectors are from the same regtest run).
const CREATE_TXID: &str = "591e02521b822d4ad2ae71679f8eb40de5e423b2627f084b0774a8ccd7442edb";

/// Serializes every test here: one `Core` runtime per process.
static LIVE_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

async fn lock() -> tokio::sync::MutexGuard<'static, ()> {
    LIVE_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

fn fresh_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!("rl-as8-{tag}-{}-{nanos}", std::process::id()));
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

/// The wallet's ledger file (B1 layout: `<data>/<chain>/wallets/<name>.sqlite`).
fn ledger_path(data_dir: &Path) -> PathBuf {
    data_dir.join("regtest").join("wallets").join("w.sqlite")
}

/// Open a ledger handle on the wallet file (B3-2 per-op pattern).
fn open_ledger(data_dir: &Path) -> Ledger {
    let path = ledger_path(data_dir);
    Ledger::open(&path, Params::REGTEST)
        .unwrap_or_else(|e| panic!("ledger open {}: {e}", path.display()))
}

/// Record `tx` in the wallet ledger as mined at `height` (plus a tip
/// covering it).
fn feed_ledger(data_dir: &Path, tx: &RawTx, height: u64, block_hash: Hash256) {
    let mut ledger = open_ledger(data_dir);
    ledger
        .apply(&LedgerEvent::Mined {
            tx: tx.clone(),
            height,
            block_hash,
        })
        .unwrap_or_else(|e| panic!("apply Mined: {e}"));
    ledger
        .apply(&LedgerEvent::Tip {
            height,
            pow_verified_through: height,
            chainlocked_height: None,
        })
        .unwrap_or_else(|e| panic!("apply Tip: {e}"));
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn hex_decode(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2), "odd hex length: {}", s.len());
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex byte"))
        .collect()
}

/// One vector's raw tx (the wire bytes, decoded — not rebuilt).
fn vector_raw(file: &str, field: &str) -> RawTx {
    let path = repo_root()
        .join("crates/rl-primitives/tests/vectors")
        .join(file);
    let json =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let v: serde_json::Value =
        serde_json::from_str(&json).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()));
    let hex = v[field]
        .as_str()
        .unwrap_or_else(|| panic!("no {field} in {}", path.display()));
    RawTx::decode(&mut Decoder::new(&hex_decode(hex)))
        .unwrap_or_else(|e| panic!("decode {field}: {e}"))
}

/// The P2PKH script of `addr` (the wallet's receive address is P2PKH).
fn p2pkh_script(addr: &Address) -> Vec<u8> {
    let h160 = match addr {
        Address::P2pkh(h) => *h,
        other => panic!("P2PKH-only test: {other:?}"),
    };
    let mut script = vec![0x76u8, 0xa9, 0x14];
    script.extend_from_slice(h160.as_bytes());
    script.push(0x88);
    script.push(0xac);
    script
}

/// A synthetic funding tx paying `addr` (P2PKH) — gives the wallet a coin
/// to spend (the ledger tracks wallet-relevant txs only).
fn synthetic_funding(addr: &Address, amount_sats: u64) -> RawTx {
    RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: Txid::ZERO,
                vout: 0,
            },
            script_sig: vec![],
            sequence: 0xFFFFFFFF,
        }],
        outputs: vec![TxOut {
            value: amount_sats,
            script: p2pkh_script(addr),
        }],
        nlocktime: 0,
        extra_payload: vec![],
    }
}

/// The wallet-relevant envelope of `v`: spends the funding's vout, pays
/// our address, and keeps `v`'s version / type / PAYLOAD byte for byte —
/// the payload is what the assertions exercise.
fn envelope(v: &RawTx, addr: &Address, funding: &RawTx) -> RawTx {
    RawTx {
        version: v.version,
        tx_type: v.tx_type,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: funding.txid(),
                vout: 0,
            },
            script_sig: vec![],
            sequence: 0xFFFFFFFF,
        }],
        outputs: vec![TxOut {
            value: 50_000_000,
            script: p2pkh_script(addr),
        }],
        nlocktime: 0,
        extra_payload: v.extra_payload.clone(),
    }
}

/// The row of `want` in `rows` (panics with the listing when missing).
fn find_row<'a>(rows: &'a [rl_core::api::TxSummary], want: &Txid) -> &'a rl_core::api::TxSummary {
    rows.iter().find(|r| r.txid == *want).unwrap_or_else(|| {
        panic!(
            "tx {:?} not in history ({} rows)",
            want.to_display_hex(),
            rows.len()
        )
    })
}

/// Raw `03 00 08 00` (the create vector's payload): the history row reads
/// as the asset's creation — `issue: Created { name }`, no consolidation
/// flag.
#[tokio::test]
async fn create_vector_summary_is_created_asset() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("as8-create").await;
    let addr = core.receive_address(None).await;
    let funding = synthetic_funding(&addr, 100_000_000);
    feed_ledger(&dir, &funding, 830, Hash256::of(b"p6-as8-create-fund"));
    let raw = vector_raw("asset_create_regtest.json", "raw_hex");
    assert_eq!(
        (raw.version, raw.tx_type),
        (3, 8),
        "the vector is a type-8 create"
    );
    let t = envelope(&raw, &addr, &funding);
    feed_ledger(&dir, &t, 831, Hash256::of(b"p6-as8-create-block"));
    let rows = core.history(HistoryQuery::default()).await;
    let row = find_row(&rows, &t.txid());
    assert!(!row.consolidation, "not a consolidation");
    assert_eq!(row.label, None);
    assert_eq!(
        row.issue,
        Some(IssueKind::Created {
            name: "RLAS1.B4DA".to_string()
        }),
        "the create row names the created asset"
    );
}

/// Raw `03 00 0a 00` (the mint vector's payload): the history row reads
/// as a mint — `issue: Minted { asset_id }` (the creating txid the
/// payload carries).
#[tokio::test]
async fn mint_vector_summary_is_minted() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("as8-mint").await;
    let addr = core.receive_address(None).await;
    let funding = synthetic_funding(&addr, 100_000_000);
    feed_ledger(&dir, &funding, 830, Hash256::of(b"p6-as8-mint-fund"));
    let raw = vector_raw("asset_mint_regtest.json", "mint1_raw_hex");
    assert_eq!(
        (raw.version, raw.tx_type),
        (3, 10),
        "the vector is a type-10 mint"
    );
    let mut t = envelope(&raw, &addr, &funding);
    t.outputs.extend(raw.outputs.iter().cloned());
    feed_ledger(&dir, &t, 832, Hash256::of(b"p6-as8-mint-block"));
    let rows = core.history(HistoryQuery::default()).await;
    let row = find_row(&rows, &t.txid());
    assert!(!row.consolidation);
    assert_eq!(
        row.issue,
        Some(IssueKind::Minted {
            asset_id: CREATE_TXID.to_string(),
            amount: Some(100 * 100_000_000)
        }),
        "the mint row names the minted asset id"
    );
}

/// A type-8 payload that does not decode: `issue` is `None` — the row
/// stays exactly as it reads today (never a panic on chain data).
#[tokio::test]
async fn garbage_payload_issue_is_none() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("as8-garbage").await;
    let addr = core.receive_address(None).await;
    let funding = synthetic_funding(&addr, 100_000_000);
    feed_ledger(&dir, &funding, 830, Hash256::of(b"p6-as8-garbage-fund"));
    // A type-8 shell with a payload that does NOT decode as `NewAssetTx`.
    let garbage = RawTx {
        version: 3,
        tx_type: 8,
        inputs: vec![],
        outputs: vec![],
        nlocktime: 0,
        extra_payload: vec![0xDE, 0xAD],
    };
    let t = envelope(&garbage, &addr, &funding);
    feed_ledger(&dir, &t, 833, Hash256::of(b"p6-as8-garbage-block"));
    let rows = core.history(HistoryQuery::default()).await;
    let row = find_row(&rows, &t.txid());
    assert_eq!(
        row.issue, None,
        "an undecodable payload keeps the row as today"
    );
    assert!(!row.consolidation);
}

/// A plain type-0 tx: untouched — no issue kind, no consolidation.
#[tokio::test]
async fn type0_tx_is_unchanged() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("as8-plain").await;
    let addr = core.receive_address(None).await;
    let raw = synthetic_funding(&addr, 1_000_000);
    feed_ledger(&dir, &raw, 834, Hash256::of(b"p6-as8-plain-block"));
    let rows = core.history(HistoryQuery::default()).await;
    let row = find_row(&rows, &raw.txid());
    assert_eq!(row.issue, None, "a type-0 tx has no issue kind");
    assert!(!row.consolidation);
}

/// `tx_detail` carries the same kind — and the special fee (fee × COIN)
/// for both shapes, so the detail's fee line shows it as for futures.
#[tokio::test]
async fn tx_detail_carries_issue_and_special_fee() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("as8-detail").await;
    let addr = core.receive_address(None).await;
    // 101 RTM in, 0.5 RTM out: 100 RTM special fee and 0.5 RTM to the miner.
    let fund1 = synthetic_funding(&addr, 101 * 100_000_000);
    let mut fund2 = fund1.clone();
    fund2.inputs[0].prev_out.vout = 1;
    feed_ledger(&dir, &fund1, 829, Hash256::of(b"p6-as8-d-fund1"));
    feed_ledger(&dir, &fund2, 830, Hash256::of(b"p6-as8-d-fund2"));
    let create_vec = vector_raw("asset_create_regtest.json", "raw_hex");
    let mint_vec = vector_raw("asset_mint_regtest.json", "mint1_raw_hex");
    let create = envelope(&create_vec, &addr, &fund1);
    let mint = envelope(&mint_vec, &addr, &fund2);
    feed_ledger(&dir, &create, 831, Hash256::of(b"p6-as8-d-create"));
    feed_ledger(&dir, &mint, 832, Hash256::of(b"p6-as8-d-mint"));

    let d = core
        .tx_detail(create.txid())
        .await
        .unwrap_or_else(|e| panic!("tx_detail(create): {e}"))
        .expect("the create tx is stored");
    assert_eq!(
        d.summary.issue,
        Some(IssueKind::Created {
            name: "RLAS1.B4DA".to_string()
        })
    );
    // The vector's core_fee is 100 RTM: 100 × 100_000_000 sats.
    assert_eq!(d.special_fee_sats, Some(100 * 100_000_000));
    assert_eq!(d.miner_fee_sats, Some(50_000_000));

    let d = core
        .tx_detail(mint.txid())
        .await
        .unwrap_or_else(|e| panic!("tx_detail(mint): {e}"))
        .expect("the mint tx is stored");
    assert_eq!(
        d.summary.issue,
        Some(IssueKind::Minted {
            asset_id: CREATE_TXID.to_string(),
            amount: None
        })
    );
    // The mint vector's core_fee is 100 RTM as well.
    assert_eq!(d.special_fee_sats, Some(100 * 100_000_000));
    assert_eq!(d.miner_fee_sats, Some(50_000_000));

    // Not our create: neither fee is ours to show.
    let theirs = envelope(
        &create_vec,
        &addr,
        &synthetic_funding(&addr, 101 * 100_000_001),
    );
    feed_ledger(&dir, &theirs, 833, Hash256::of(b"p6-as8-d-theirs"));
    let d = core
        .tx_detail(theirs.txid())
        .await
        .unwrap_or_else(|e| panic!("tx_detail(theirs): {e}"))
        .expect("it pays us");
    assert_eq!((d.miner_fee_sats, d.special_fee_sats), (None, None));
}

/// A name Core could not confirm is not shown: the payload of a transaction
/// nobody mined can hold any text.
#[tokio::test]
async fn an_impossible_asset_name_is_not_shown() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("as8-name").await;
    let addr = core.receive_address(None).await;
    let funding = synthetic_funding(&addr, 100_000_000);
    feed_ledger(&dir, &funding, 830, Hash256::of(b"p6-as8-name-fund"));
    let mut t = envelope(
        &vector_raw("asset_create_regtest.json", "raw_hex"),
        &addr,
        &funding,
    );
    let name = b"RLAS1.B4DA";
    let at = t
        .extra_payload
        .windows(name.len())
        .position(|w| w == name)
        .expect("the name is in the payload");
    t.extra_payload[at + 3] = b'\n';
    feed_ledger(&dir, &t, 831, Hash256::of(b"p6-as8-name-block"));
    let rows = core.history(HistoryQuery::default()).await;
    assert_eq!(find_row(&rows, &t.txid()).issue, None);
}
