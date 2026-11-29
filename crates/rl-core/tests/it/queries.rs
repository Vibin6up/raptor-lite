//! P3-B4-1 acceptance: the five query rows over B1's ledger (api.rs rows
//! 526/531/536/541/574) + the TxStatus contract change.
//!
//! Unit paths (fake-free, no network): `history` filters and newest-first
//! ordering, `tx_detail` fee math from known/unknown inputs, the futures
//! countdown (maturity trigger), `assets` v0-empty, `set_settings`
//! round-trip into the shared `settings` table, and the no-wallet shape
//! (empty reads / typed `NoWallet` write).
//!
//! `Core` keeps one process-wide runtime slot, so every test takes the
//! live lock (chainlock_live pattern) and shuts its core down.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rl_core::api::{
    Core, CoreConfig, CreateWallet, Direction, HistoryQuery, SecretString, SendAmount, SendRequest,
    ServicesSettings, Settings, TxStatus,
};
use rl_core::{Address, Chain, Params};
use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::script::Script;
use rl_primitives::tx::{AssetTransfer, FutureTx, OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_store::WalletDb;
use rl_wallet::ledger::{Ledger, LedgerEvent};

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
    let d = std::env::temp_dir().join(format!("rl-queries-{tag}-{}-{nanos}", std::process::id()));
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

/// A started Core WITHOUT a wallet (no `create_wallet`).
async fn start_no_wallet(tag: &str) -> CoreOnly {
    let cfg = CoreConfig {
        data_dir: fresh_dir(tag),
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: vec![],
        paranoid: false,
    };
    CoreOnly::new(Core::start(cfg).unwrap_or_else(|e| panic!("Core::start: {e}")))
}

/// The wallet's ledger file (B1 layout: `<data>/<chain>/wallets/<name>.sqlite`).
fn ledger_path(data_dir: &Path) -> PathBuf {
    data_dir.join("regtest").join("wallets").join("w.sqlite")
}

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

/// A synthetic funding tx paying `addr` (P2PKH) — feeds the ledger without
/// a node.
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

/// A type-7 future tx locking `amount_sats` to `addr` (vout 0) with the
/// given triggers (`-1` disables a trigger).
fn future_tx(addr: &Address, amount_sats: u64, maturity: i32, lock_time: i32) -> RawTx {
    let payload = FutureTx {
        version: 1,
        maturity,
        lock_time,
        lock_output_index: 0,
        fee: 0,
        updatable_by_destination: false,
        ex_chain_type: 0,
        external_payout_script: vec![],
        external_txid: Txid::ZERO,
        external_confirmations: 0,
        inputs_hash: Hash256::ZERO,
    };
    let mut enc = Encoder::new();
    payload.encode(&mut enc).expect("encode FutureTx");
    // spec 04: vExtraPayload is present only when `version == 3 && tx_type != 0`.
    RawTx {
        version: 3,
        tx_type: 7,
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
        extra_payload: enc.finish(),
    }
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

/// Relay `tx` unconfirmed by `peers` peers (2+ promotes Unverified →
/// Pending; 1 keeps it Unverified).
fn feed_unconfirmed(data_dir: &Path, tx: &RawTx, peers: u32) {
    let mut ledger = open_ledger(data_dir);
    ledger
        .apply(&LedgerEvent::SeenUnconfirmed {
            tx: tx.clone(),
            peers,
        })
        .unwrap_or_else(|e| panic!("apply SeenUnconfirmed: {e}"));
}

/// We broadcast `tx` ourselves — counts as a second confirmation source
/// (Unverified → Pending).
fn feed_own_broadcast(data_dir: &Path, tx: &RawTx) {
    let mut ledger = open_ledger(data_dir);
    ledger
        .apply(&LedgerEvent::OwnBroadcast { tx: tx.clone() })
        .unwrap_or_else(|e| panic!("apply OwnBroadcast: {e}"));
}

/// Advance the ledger's tip (re-runs the §5.13 Final rule).
fn advance_tip(data_dir: &Path, height: u64) {
    let mut ledger = open_ledger(data_dir);
    ledger
        .apply(&LedgerEvent::Tip {
            height,
            pow_verified_through: height,
            chainlocked_height: None,
        })
        .unwrap_or_else(|e| panic!("apply Tip: {e}"));
}

/// Stored `transactions` times: txid → Unix seconds.
fn stored_times(data_dir: &Path) -> HashMap<Txid, i64> {
    let db = WalletDb::open(ledger_path(data_dir)).expect("open wallet db");
    let mut stmt = db
        .conn()
        .prepare("SELECT txid, time FROM transactions")
        .expect("prepare");
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?)))
        .expect("query")
        .collect::<Result<Vec<_>, _>>()
        .expect("rows");
    rows.into_iter()
        .map(|(b, t)| (Txid::from_stored(b.try_into().expect("32-byte txid")), t))
        .collect()
}

/// A stranger payee NOT in this wallet — its outputs never count as "received"
/// by us (Fable 020 direction test).
fn stranger(seed: u8) -> Address {
    let mut h = [0u8; 20];
    h[0] = 0xF0;
    h[1] = seed;
    Address::p2pkh(Hash160::from_stored(h))
}

/// A spend that consumes our tracked coin `input`, pays a stranger `pay` and
/// returns `change` to one of our own addresses — net_sats < 0, so it reads as
/// "sent".
fn synthetic_spend(
    input: OutPoint,
    pay_to: &Address,
    pay: u64,
    change_to: &Address,
    change: u64,
) -> RawTx {
    RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: input,
            script_sig: vec![],
            sequence: 0xFFFFFFFF,
        }],
        outputs: vec![
            TxOut {
                value: pay,
                script: p2pkh_script(pay_to),
            },
            TxOut {
                value: change,
                script: p2pkh_script(change_to),
            },
        ],
        nlocktime: 0,
        extra_payload: vec![],
    }
}

/// Record the given header times and feed many mined txs through ONE ledger
/// handle (efficient for big ledgers; one handle so the recorded times are
/// visible to the `Mined` applies), then a single tip covering them.
fn feed_mined_timed(
    data_dir: &Path,
    header_times: &[(u64, i64)],
    feeds: &[(RawTx, u64)],
    tip: u64,
) {
    let mut ledger = open_ledger(data_dir);
    if !header_times.is_empty() {
        ledger
            .note_header_times(header_times)
            .unwrap_or_else(|e| panic!("note header times: {e}"));
    }
    for (tx, height) in feeds {
        ledger
            .apply(&LedgerEvent::Mined {
                tx: tx.clone(),
                height: *height,
                block_hash: Hash256::of(format!("block-{}", height).as_bytes()),
            })
            .unwrap_or_else(|e| panic!("apply Mined @{}: {e}", height));
    }
    ledger
        .apply(&LedgerEvent::Tip {
            height: tip,
            pow_verified_through: tip,
            chainlocked_height: None,
        })
        .unwrap_or_else(|e| panic!("apply Tip: {e}"));
}

// ---------------------------------------------------------------------------
// 526 — history

#[tokio::test]
async fn history_filters_and_newest_first_ordering() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("hist").await;
    let a_mom = core.receive_address(Some("Mom".to_string())).await;
    let a_plain1 = core.receive_address(None).await;
    let a_plain2 = core.receive_address(None).await;

    // Three distinct wall-clock times: the ledger stores now_secs, so the
    // feeds are spaced >1 s apart to make the windows deterministic.
    let f1 = synthetic_funding(&a_mom, 100_000);
    feed_ledger(&dir, &f1, 10, Hash256::of(b"block-10"));
    std::thread::sleep(Duration::from_millis(1_100));
    let f2 = synthetic_funding(&a_plain1, 50_000);
    feed_ledger(&dir, &f2, 20, Hash256::of(b"block-20"));
    std::thread::sleep(Duration::from_millis(1_100));
    let f3 = synthetic_funding(&a_plain2, 25_000);
    feed_unconfirmed(&dir, &f3, 1);
    feed_own_broadcast(&dir, &f3);

    // Default: all rows, newest first, statuses per §6.3 (tip 20 ⇒ f1 is
    // PoW-final, f2 one confirmation, f3 our own broadcast pending).
    let all = core.history(HistoryQuery::default()).await;
    assert_eq!(all.len(), 3, "expected 3 rows: {all:?}");
    assert_eq!(all[0].txid, f3.txid());
    assert_eq!(all[1].txid, f2.txid());
    assert_eq!(all[2].txid, f1.txid());
    assert_eq!(
        all[0].status,
        TxStatus::Unconfirmed,
        "own broadcast pending"
    );
    assert_eq!(all[1].status, TxStatus::Confirmed);
    assert_eq!(all[2].status, TxStatus::Final, "11 confirmations ≥ 6");
    assert_eq!(all[0].net_sats, 25_000);
    assert_eq!(all[1].net_sats, 50_000);
    assert_eq!(all[2].net_sats, 100_000);
    assert_eq!(all[2].label.as_deref(), Some("Mom"));
    assert_eq!(all[1].label, None);
    assert_eq!(all[0].height, None); // mempool
    assert_eq!(all[2].height, Some(10));

    // Inclusive timestamp window: drop f1, keep f2 + f3.
    let times = stored_times(&dir);
    let t1 = times[&f1.txid()];
    let t3 = times[&f3.txid()];
    let mid = core
        .history(HistoryQuery {
            from: Some(t1 + 1),
            to: Some(t3),
            ..HistoryQuery::default()
        })
        .await;
    assert_eq!(mid.len(), 2, "window [t1+1, t3]: {mid:?}");
    assert_eq!(mid[0].txid, f3.txid());
    assert_eq!(mid[1].txid, f2.txid());

    // A window past everything is empty.
    let none = core
        .history(HistoryQuery {
            from: Some(t3 + 1),
            ..HistoryQuery::default()
        })
        .await;
    assert!(none.is_empty(), "past window: {none:?}");

    // Label filter (exact match on the address-book label).
    let mom = core
        .history(HistoryQuery {
            label: Some("Mom".into()),
            ..HistoryQuery::default()
        })
        .await;
    assert_eq!(mom.len(), 1, "label Mom: {mom:?}");
    assert_eq!(mom[0].txid, f1.txid());

    // Row cap (newest first preserved).
    let two = core
        .history(HistoryQuery {
            limit: Some(2),
            ..HistoryQuery::default()
        })
        .await;
    assert_eq!(two.len(), 2, "limit 2: {two:?}");
    assert_eq!(two[0].txid, f3.txid());
    assert_eq!(two[1].txid, f2.txid());

    // Asset filter: unknown asset matches nothing; base RTM (`None`)
    // matched the three non-asset entries above.
    let no_asset = core
        .history(HistoryQuery {
            asset_id: Some("00".repeat(32)),
            ..HistoryQuery::default()
        })
        .await;
    assert!(no_asset.is_empty(), "no asset entries: {no_asset:?}");

    core.stop();
}

/// P4-G-F6: the base-RTM view (`asset_id: None`) lists every tx that moves
/// RTM — a pure asset receipt (RTM net 0) stays out of it, while an asset
/// send that pays its fee from the wallet's RTM (with RTM change) is in it
/// with `net_sats == -fee`. The base rows' `net_sats` sum equals the
/// wallet's RTM balance.
#[tokio::test]
async fn history_base_view_lists_every_tx_that_moves_rtm() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("hist-base").await;
    let a = core.receive_address(None).await;
    let stranger = Address::p2pkh(Hash160::of(&[0x77u8; 20]));
    const ASSET: &str = "aa11bb22cc33dd44ee55ff6600112233445566778899aabbccddeeff0011";
    let h160 = match a {
        Address::P2pkh(h) => h,
        other => panic!("P2PKH-only test: {other:?}"),
    };

    // An asset-transfer output paying `to` `amount` of ASSET (Core
    // `BuildAssetTransaction`; `value = 0` — assets are 0 RTM).
    let asset_out = |to: Hash160, amount: i64| {
        let transfer = AssetTransfer {
            asset_id: ASSET.into(),
            is_unique: false,
            unique_id: None,
            amount,
        };
        Script::p2pkh_asset_transfer(to, &transfer)
            .unwrap()
            .as_bytes()
            .to_vec()
    };

    // Funding: 100_000 sats of RTM to `a` at h10.
    let funding = synthetic_funding(&a, 100_000);
    feed_ledger(&dir, &funding, 10, Hash256::of(b"block-10"));
    std::thread::sleep(Duration::from_millis(1_100));

    // A pure asset receipt: 5 of ASSET to `a`, 0 RTM — no RTM legs at all.
    let receipt = RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: Txid::ZERO,
                vout: 1,
            },
            script_sig: vec![],
            sequence: 0xFFFFFFFF,
        }],
        outputs: vec![TxOut {
            value: 0,
            script: asset_out(h160, 5),
        }],
        nlocktime: 0,
        extra_payload: vec![],
    };
    feed_ledger(&dir, &receipt, 20, Hash256::of(b"block-20"));
    std::thread::sleep(Duration::from_millis(1_100));

    // An asset send paying its fee from RTM: consumes the funding coin
    // (100_000), pays 3 of ASSET to a stranger (0 RTM) and 99_900 of RTM
    // change back to `a` ⇒ fee 100, RTM net −100.
    let spend = RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: funding.txid(),
                vout: 0,
            },
            script_sig: vec![],
            sequence: 0xFFFFFFFF,
        }],
        outputs: vec![
            TxOut {
                value: 0,
                script: asset_out(
                    match stranger {
                        Address::P2pkh(h) => h,
                        other => panic!("P2PKH-only test: {other:?}"),
                    },
                    3,
                ),
            },
            TxOut {
                value: 99_900,
                script: p2pkh_script(&a),
            },
        ],
        nlocktime: 0,
        extra_payload: vec![],
    };
    feed_unconfirmed(&dir, &spend, 1);
    feed_own_broadcast(&dir, &spend);

    // Base view: funding (+100_000) and the spend (−100) — the receipt's
    // RTM net is 0, so it is not a base-RTM entry.
    let base = core.history(HistoryQuery::default()).await;
    assert_eq!(base.len(), 2, "base view: {base:?}");
    assert_eq!(base[0].txid, spend.txid(), "newest first");
    assert_eq!(base[1].txid, funding.txid());
    assert_eq!(base[0].net_sats, -100, "the asset send's base row is −fee");
    assert_eq!(base[1].net_sats, 100_000);
    assert!(
        !base.iter().any(|r| r.txid == receipt.txid()),
        "pure asset receipt is not in the base view: {base:?}"
    );

    // The asset view: both asset entries, receipt included.
    let asset_view = core
        .history(HistoryQuery {
            asset_id: Some(ASSET.into()),
            ..HistoryQuery::default()
        })
        .await;
    assert_eq!(asset_view.len(), 2, "asset view: {asset_view:?}");
    let ids = [asset_view[0].txid, asset_view[1].txid];
    assert!(ids.contains(&receipt.txid()), "receipt in asset view");
    assert!(ids.contains(&spend.txid()), "spend in asset view");

    // The base rows' net_sats sum equals the wallet's RTM balance (asset
    // rows are 0 RTM and out of it by consensus).
    let b = open_ledger(&dir)
        .balances()
        .unwrap_or_else(|e| panic!("balances: {e}"));
    let total_rtm = b.available as i64 + b.pending as i64 + b.locked as i64;
    let sum: i64 = base.iter().map(|r| r.net_sats).sum();
    assert_eq!(sum, total_rtm, "base rows sum ≠ wallet RTM balance");
    assert_eq!(total_rtm, 99_900, "funding spent, 99_900 change back");

    core.stop();
}

/// P6-X23 (delta a5 Fable F1): an asset received with no RTM and later sent
/// on in full. The asset is no longer held, so the base view plus one view
/// per held asset (the export's old read) misses the receive; `history_all`
/// has every wallet tx in the window. P6-X23-N1: the send's detail names
/// the asset coin it spent on that input (the CSV's asset net needs it).
/// Red: `history_all` keeping the base view's cut (2 rows), and an input
/// `asset` of `None`.
#[tokio::test]
async fn history_all_keeps_an_asset_receive_after_the_asset_is_gone() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("hist-all").await;
    let a = core.receive_address(None).await;
    const ASSET: &str = "bb11bb22cc33dd44ee55ff6600112233445566778899aabbccddeeff0011";
    let hash = |addr: &Address| match addr {
        Address::P2pkh(h) => *h,
        other => panic!("P2PKH-only test: {other:?}"),
    };
    let transfer = AssetTransfer {
        asset_id: ASSET.into(),
        is_unique: false,
        unique_id: None,
        amount: 100,
    };
    let asset_out = |to: Hash160| {
        Script::p2pkh_asset_transfer(to, &transfer)
            .unwrap()
            .as_bytes()
            .to_vec()
    };
    let input = |txid: Txid, vout: u32| TxIn {
        prev_out: OutPoint { txid, vout },
        script_sig: vec![],
        sequence: 0xFFFFFFFF,
    };
    let tx = |inputs: Vec<TxIn>, outputs: Vec<TxOut>| RawTx {
        version: 1,
        tx_type: 0,
        inputs,
        outputs,
        nlocktime: 0,
        extra_payload: vec![],
    };

    let funding = synthetic_funding(&a, 100_000);
    feed_ledger(&dir, &funding, 10, Hash256::of(b"block-10"));
    std::thread::sleep(Duration::from_millis(1_100));
    // 100 of ASSET to `a`, 0 RTM: RTM-neutral.
    let receipt = tx(
        vec![input(Txid::ZERO, 2)],
        vec![TxOut {
            value: 0,
            script: asset_out(hash(&a)),
        }],
    );
    feed_ledger(&dir, &receipt, 20, Hash256::of(b"block-20"));
    std::thread::sleep(Duration::from_millis(1_100));
    // All 100 on to a stranger; the fee (100) from the RTM coin.
    let spend = tx(
        vec![input(receipt.txid(), 0), input(funding.txid(), 0)],
        vec![
            TxOut {
                value: 0,
                script: asset_out(hash(&stranger(9))),
            },
            TxOut {
                value: 99_900,
                script: p2pkh_script(&a),
            },
        ],
    );
    feed_ledger(&dir, &spend, 30, Hash256::of(b"block-30"));

    // The old read: the base view plus one view per held asset.
    let held = core.assets().await;
    assert!(held.is_empty(), "the asset is gone: {held:?}");
    let base: Vec<Txid> = core
        .history(HistoryQuery::default())
        .await
        .iter()
        .map(|r| r.txid)
        .collect();
    assert_eq!(base, vec![spend.txid(), funding.txid()], "no receipt");

    let all = core.history_all(None, None).await.expect("history_all");
    let ids: Vec<Txid> = all.iter().map(|r| r.txid).collect();
    assert_eq!(
        ids,
        vec![spend.txid(), receipt.txid(), funding.txid()],
        "every wallet tx, newest first"
    );
    assert_eq!(all[1].net_sats, 0, "the receipt moved no RTM");
    assert_eq!(all[0].net_sats, -100, "the spend's RTM net is the fee");
    // The window applies.
    let times = stored_times(&dir);
    let only = core
        .history_all(Some(times[&receipt.txid()]), Some(times[&receipt.txid()]))
        .await
        .expect("a window");
    assert_eq!(
        only.iter().map(|r| r.txid).collect::<Vec<_>>(),
        vec![receipt.txid()]
    );

    // P6-X23-N1: the spent asset coin's transfer rides its input.
    let d = core
        .tx_detail(spend.txid())
        .await
        .expect("reads")
        .expect("spend detail");
    assert!(d.inputs[0].is_ours && d.inputs[1].is_ours);
    assert_eq!(
        d.inputs[0].asset.as_ref(),
        Some(&transfer),
        "the asset coin"
    );
    assert_eq!(d.inputs[1].asset, None, "the RTM coin");

    core.stop();
    let none = start_no_wallet("hist-all-none").await;
    assert_eq!(none.history_all(None, None).await, Ok(vec![]), "no wallet");
    none.stop();
}

/// Fable 020 item 1 (direction). The newest 200 rows are all receives; a few
/// older sends live beyond them. A client-side filter over the first page sees
/// no sends — the query-side filter reaches them.
#[tokio::test]
async fn history_direction_sent_reaches_rows_beyond_first_page() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("hist-dir").await;
    let a_recv = core.receive_address(None).await;
    let a_change = core.receive_address(None).await;

    // 200 receives on a newer timestamp, then 4 older spends (net_sats < 0)
    // consuming four of those coins. The newest 200 rows are therefore all
    // receives.
    let t_new: i64 = 2_000_000;
    let t_old: i64 = 1_000_000;
    let mut ht: Vec<(u64, i64)> = Vec::new();
    let mut feeds: Vec<(RawTx, u64)> = Vec::new();
    let mut funding: Vec<Txid> = Vec::new();
    for i in 0..200u64 {
        let h = 100 + i;
        ht.push((h, t_new));
        let f = synthetic_funding(&a_recv, 100_000 + i);
        funding.push(f.txid());
        feeds.push((f, h));
    }
    for (i, h) in (300u64..304).enumerate() {
        ht.push((h, t_old));
        let s = synthetic_spend(
            OutPoint {
                txid: funding[i],
                vout: 0,
            },
            &stranger(i as u8),
            80_000,
            &a_change,
            19_000 + i as u64,
        );
        feeds.push((s, h));
    }
    feed_mined_timed(&dir, &ht, &feeds, 320);

    // The first page (newest 200) is all receives — no sends among them.
    let first = core
        .history(HistoryQuery {
            limit: Some(200),
            ..HistoryQuery::default()
        })
        .await;
    assert_eq!(first.len(), 200, "first page full: {}", first.len());
    assert!(
        first.iter().all(|r| r.net_sats > 0),
        "first page all receives"
    );

    // The query-side direction filter reaches the older sends.
    let sent = core
        .history(HistoryQuery {
            direction: Some(Direction::Sent),
            ..HistoryQuery::default()
        })
        .await;
    assert_eq!(sent.len(), 4, "Sent = the older 4 spends: {sent:?}");
    assert!(
        sent.iter().all(|r| r.net_sats < 0),
        "sent rows are negative"
    );

    let recv = core
        .history(HistoryQuery {
            direction: Some(Direction::Received),
            ..HistoryQuery::default()
        })
        .await;
    assert_eq!(recv.len(), 200, "Received = the 200 receives: {recv:?}");
    assert!(
        recv.iter().all(|r| r.net_sats > 0),
        "received rows are positive"
    );

    core.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fable 020 item 2 (label search). A case-insensitive substring match — "ali"
/// finds "Alice"; the old exact, case-sensitive match would not.
#[tokio::test]
async fn history_label_is_case_insensitive_substring() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("hist-label").await;
    let a_alice = core.receive_address(Some("Alice".to_string())).await;
    let a_bob = core.receive_address(Some("Bob".to_string())).await;

    let f_a = synthetic_funding(&a_alice, 70_000);
    feed_ledger(&dir, &f_a, 10, Hash256::of(b"block-a"));
    let f_b = synthetic_funding(&a_bob, 30_000);
    feed_ledger(&dir, &f_b, 20, Hash256::of(b"block-b"));

    // Substring + case-insensitive: "ali"/"ALI"/"alic" all match "Alice".
    for needle in ["ali", "ALI", "alic", "Alice"] {
        let rows = core
            .history(HistoryQuery {
                label: Some(needle.into()),
                ..HistoryQuery::default()
            })
            .await;
        assert_eq!(rows.len(), 1, "\"{needle}\" matches only Alice: {rows:?}");
        assert_eq!(rows[0].txid, f_a.txid());
    }

    // A needle matching no label finds nothing (not a wildcard).
    let none = core
        .history(HistoryQuery {
            label: Some("zzz".into()),
            ..HistoryQuery::default()
        })
        .await;
    assert!(none.is_empty(), "no label matches zzz: {none:?}");

    // "bob" finds Bob, and only Bob.
    let bob = core
        .history(HistoryQuery {
            label: Some("bob".into()),
            ..HistoryQuery::default()
        })
        .await;
    assert_eq!(bob.len(), 1, "bob finds Bob: {bob:?}");
    assert_eq!(bob[0].txid, f_b.txid());

    core.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fable 020 item 3 (keyset paging). 250 rows on ONE timestamp: the old
/// inclusive `to = oldest` request stalled when they shared a timestamp, and
/// re-returned the same 200. The exclusive `(time, txid)` cursor pages through
/// all 250 exactly once.
#[tokio::test]
async fn history_keyset_pages_equal_timestamp_rows_exactly_once() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("hist-keyset").await;
    let a_recv = core.receive_address(None).await;

    // 250 receives, all stamped with the same block time (distinct values keep
    // the txids distinct).
    let t: i64 = 1_234_567;
    let mut ht: Vec<(u64, i64)> = Vec::new();
    let mut feeds: Vec<(RawTx, u64)> = Vec::new();
    for i in 0..250u64 {
        let h = 100 + i;
        ht.push((h, t));
        feeds.push((synthetic_funding(&a_recv, 50_000 + i), h));
    }
    feed_mined_timed(&dir, &ht, &feeds, 400);

    // Page 1: the newest 200 (all share the timestamp → ordered by txid DESC).
    let p1 = core
        .history(HistoryQuery {
            limit: Some(200),
            ..HistoryQuery::default()
        })
        .await;
    assert_eq!(p1.len(), 200, "page 1 full: {}", p1.len());
    assert!(
        p1.iter().all(|r| r.timestamp == t),
        "page 1 all on the same timestamp"
    );

    // The keyset cursor = the last (oldest) row of page 1.
    let last = p1.last().expect("page 1 non-empty");
    let cursor = (last.timestamp, last.txid);

    // Page 2: strictly after the cursor → the remaining 50, no repeats.
    let p2 = core
        .history(HistoryQuery {
            before: Some(cursor),
            limit: Some(200),
            ..HistoryQuery::default()
        })
        .await;
    assert_eq!(p2.len(), 50, "page 2 = the remaining 50: {}", p2.len());

    // Union of both pages: all 250 rows, each exactly once.
    let mut seen: HashSet<Txid> = p1.iter().map(|r| r.txid).collect();
    for r in &p2 {
        assert!(
            seen.insert(r.txid),
            "txid {} duplicated across pages",
            r.txid.to_display_hex()
        );
    }
    assert_eq!(seen.len(), 250, "all 250 rows exactly once");

    core.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 531 — tx_detail

#[tokio::test]
async fn tx_detail_fee_math_from_known_inputs() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("detail").await;
    let a = core.receive_address(None).await;
    let stranger = Address::p2pkh(Hash160::of(&[0x42u8; 20]));

    // 100_000 in at h10, then our own spend: 60_000 out + 39_900 change ⇒
    // fee 100.
    let funding = synthetic_funding(&a, 100_000);
    feed_ledger(&dir, &funding, 10, Hash256::of(b"block-10"));
    let spend = RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: funding.txid(),
                vout: 0,
            },
            script_sig: vec![],
            sequence: 0xFFFFFFFF,
        }],
        outputs: vec![
            TxOut {
                value: 60_000,
                script: p2pkh_script(&stranger),
            },
            TxOut {
                value: 39_900,
                script: p2pkh_script(&a),
            },
        ],
        nlocktime: 0,
        extra_payload: vec![],
    };
    feed_unconfirmed(&dir, &spend, 1);
    feed_own_broadcast(&dir, &spend);

    let d = core
        .tx_detail(spend.txid())
        .await
        .expect("reads")
        .unwrap_or_else(|| panic!("spend {} unknown", spend.txid()));
    assert_eq!(d.summary.status, TxStatus::Unconfirmed);
    assert_eq!(d.summary.height, None, "unconfirmed spend has no height");
    assert_eq!(d.summary.net_sats, 39_900 - 100_000, "change − spent");
    assert_eq!(d.summary.label, None);

    // The known input: exact script from the stored funding raw, value and
    // address resolved.
    assert_eq!(d.inputs.len(), 1);
    assert_eq!(d.inputs[0].value_sats, Some(100_000));
    assert_eq!(d.inputs[0].address, Some(a.clone()));
    assert!(d.inputs[0].is_ours);
    assert_eq!(d.inputs[0].script, p2pkh_script(&a), "exact stored bytes");
    assert_eq!(d.inputs[0].asset, None);

    // Outputs: value, ours/stranger split.
    assert_eq!(d.outputs.len(), 2);
    assert_eq!(d.outputs[0].value_sats, Some(60_000));
    assert_eq!(d.outputs[0].address, Some(stranger));
    assert!(!d.outputs[0].is_ours);
    assert_eq!(d.outputs[1].value_sats, Some(39_900));
    assert!(d.outputs[1].is_ours);

    // Fee math: sum(in) − sum(out) with every input known.
    assert_eq!(d.miner_fee_sats, Some(100));
    assert_eq!(d.special_fee_sats, None, "v0: no special fees");

    // A tx the ledger never saw.
    let ghost_id = Hash256::of(b"never-seen-by-the-ledger");
    assert!(core.tx_detail(ghost_id).await.expect("reads").is_none());

    // An unknown input ⇒ `miner_fee_sats` None, and the input carries no
    // value. P6-M9: it carries its own scriptSig; a standard P2PKH spend
    // (`<DER sig> <pubkey>`) also names its address — here the generator
    // point's compressed key, hash160 751e76e8… (the well-known vector).
    let mut sig = vec![0x30, 0x44, 0x02, 0x20];
    sig.extend([0x11; 32]);
    sig.extend([0x02, 0x20]);
    sig.extend([0x22; 32]);
    sig.push(0x01);
    let g_key: Vec<u8> = (0..33)
        .map(|i| {
            let hex = "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
            u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).expect("hex")
        })
        .collect();
    let mut p2pkh_sig_script = vec![71u8];
    p2pkh_sig_script.extend(&sig);
    p2pkh_sig_script.push(33);
    p2pkh_sig_script.extend(&g_key);
    let g_hash: [u8; 20] = [
        0x75, 0x1e, 0x76, 0xe8, 0x19, 0x91, 0x96, 0xd4, 0x54, 0x94, 0x1c, 0x45, 0xd1, 0xb3, 0xa3,
        0x23, 0xf1, 0x43, 0x3b, 0xd6,
    ];
    let ghost = RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![
            TxIn {
                prev_out: OutPoint {
                    txid: Hash256::of(b"ghost-prevout-not-in-ledger"),
                    vout: 0,
                },
                script_sig: vec![],
                sequence: 0xFFFFFFFF,
            },
            TxIn {
                prev_out: OutPoint {
                    txid: Hash256::of(b"ghost-prevout-p2pkh-spend"),
                    vout: 1,
                },
                script_sig: p2pkh_sig_script.clone(),
                sequence: 0xFFFFFFFF,
            },
        ],
        outputs: vec![TxOut {
            value: 10_000,
            script: p2pkh_script(&a),
        }],
        nlocktime: 0,
        extra_payload: vec![],
    };
    feed_unconfirmed(&dir, &ghost, 1);
    let g = core
        .tx_detail(ghost.txid())
        .await
        .expect("reads")
        .unwrap_or_else(|| panic!("ghost {} unknown", ghost.txid()));
    assert_eq!(g.summary.status, TxStatus::Unverified, "one relay only");
    assert_eq!(g.summary.net_sats, 10_000, "received, spend untracked");
    assert_eq!(g.inputs[0].value_sats, None);
    assert_eq!(
        g.inputs[0].script,
        Vec::<u8>::new(),
        "its (empty) scriptSig"
    );
    assert_eq!(g.inputs[0].address, None, "an empty scriptSig names nobody");
    assert!(!g.inputs[0].is_ours);
    // P6-M9: the P2PKH spend's scriptSig passes through and names the
    // spender's address; the value stays unknown.
    assert_eq!(g.inputs[1].script, p2pkh_sig_script, "the scriptSig itself");
    assert_eq!(
        g.inputs[1].address,
        Some(Address::p2pkh(Hash160::from_stored(g_hash))),
        "hash160 of the public key in the scriptSig"
    );
    assert_eq!(g.inputs[1].value_sats, None, "no previous output");
    assert!(!g.inputs[1].is_ours);
    assert_eq!(g.miner_fee_sats, None, "unknown input value");

    core.stop();
}

// ---------------------------------------------------------------------------
// 541 — futures

#[tokio::test]
async fn futures_list_countdown_and_maturity_trigger() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("futures").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let a = core.receive_address(None).await;
    let b = core.receive_address(None).await;

    let fut = future_tx(&a, 40_000, 5, -1); // block-count trigger only
    feed_ledger(&dir, &fut, 10, Hash256::of(b"block-10"));

    // Locked at tip 10: (10 + 1) − 10 = 1 < 5.
    let futs = core.futures().await;
    assert_eq!(futs.len(), 1, "one future coin: {futs:?}");
    let l = &futs[0];
    assert_eq!(l.txid, fut.txid());
    assert_eq!(l.amount_sats, 40_000);
    assert_eq!(l.maturity, Some(5));
    assert_eq!(l.lock_time, None, "-1 disables the time trigger");
    assert_eq!(l.confirmed_height, Some(10));
    assert!(l.confirmed_time.is_some());
    assert!(!l.spendable, "tip 10 ⇒ (tip+1)−h = 1 < 5");

    // One block before the boundary, tip 13: (13 + 1) − 10 = 4 < 5 —
    // `future list` says locked (the CLI's `blocks_left` is 1 there,
    // (10 + 5) − (13 + 1)) and a normal send can't select the coin
    // either: ONE rule, no copy in rl-core (P4-B1-F3).
    advance_tip(&dir, 13);
    assert!(
        !core.futures().await[0].spendable,
        "tip 13 ⇒ 4 < 5 ⇒ locked"
    );
    assert!(
        core.draft_send(SendRequest {
            to: b.clone(),
            amount: SendAmount::Sats(10_000),
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .is_err(),
        "tip 13: the locked coin is not selectable"
    );

    // The boundary block, tip 14: (14 + 1) − 10 = 5 == maturity ⇒ the
    // ledger matures the coin, and `futures()` agrees with coin
    // selection — the pre-F3 old-rule copy said "locked" here.
    advance_tip(&dir, 14);
    let futs2 = core.futures().await;
    assert_eq!(futs2.len(), 1);
    assert!(
        futs2[0].spendable,
        "tip 14 ⇒ (tip+1)−h == m ⇒ spendable: {futs2:?}"
    );
    let d = core
        .draft_send(SendRequest {
            to: b,
            amount: SendAmount::Sats(10_000),
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .unwrap_or_else(|e| panic!("normal send of a matured future: {e}"));
    assert_eq!(d.inputs.len(), 1, "only the future coin funds it: {d:?}");
    assert_eq!(
        d.inputs[0].value_sats,
        Some(40_000),
        "the single input IS the matured future outpoint"
    );

    core.stop();
}

// ---------------------------------------------------------------------------
// 536 — assets

#[tokio::test]
async fn assets_are_empty_in_v0() {
    let _lock = lock().await;
    let (core, _dir) = start_wallet("assets").await;
    assert!(
        core.assets().await.is_empty(),
        "v0: assets arrive with P4-B2"
    );
    core.stop();
}

// ---------------------------------------------------------------------------
// 574 — set_settings

#[tokio::test]
async fn set_settings_round_trips_the_shared_table() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("settings").await;

    core.set_settings(Settings {
        fee_rate_sats_per_vb: Some(7),
        paranoid: true,
        services: ServicesSettings::default(),
    })
    .await
    .unwrap_or_else(|e| panic!("set_settings: {e}"));
    {
        let db = WalletDb::open(ledger_path(&dir)).expect("open wallet db");
        assert_eq!(
            db.settings_get("settings/fee_rate").expect("read fee"),
            Some("7".into()),
            "draft_send reads this key"
        );
        assert_eq!(
            db.settings_get("settings/paranoid").expect("read paranoid"),
            Some("1".into())
        );
        // P4-B4-1 contract change: the five outbound-service settings land
        // under settings/services/* (defaults here, from ServicesSettings::default()).
        assert_eq!(
            db.settings_get("settings/services/fiat_price")
                .expect("read fiat_price"),
            Some("1".into())
        );
        assert_eq!(
            db.settings_get("settings/services/fiat_currency")
                .expect("read fiat_currency"),
            Some("usd".into())
        );
        assert_eq!(
            db.settings_get("settings/services/update_check")
                .expect("read update_check"),
            Some("1".into())
        );
        assert_eq!(
            db.settings_get("settings/services/ipfs_previews")
                .expect("read ipfs_previews"),
            Some("ask".into())
        );
        assert_eq!(
            db.settings_get("settings/services/ipfs_gateway")
                .expect("read ipfs_gateway"),
            Some("https://ipfs.io".into())
        );
    }

    // Clearing: fee back to the NORMAL preset (empty value = unset),
    // paranoid off.
    core.set_settings(Settings {
        fee_rate_sats_per_vb: None,
        paranoid: false,
        services: ServicesSettings::default(),
    })
    .await
    .unwrap_or_else(|e| panic!("set_settings: {e}"));
    {
        let db = WalletDb::open(ledger_path(&dir)).expect("open wallet db");
        assert_eq!(
            db.settings_get("settings/fee_rate").expect("read fee"),
            Some(String::new()),
            "cleared fee reads back as unset"
        );
        assert_eq!(
            db.settings_get("settings/paranoid").expect("read paranoid"),
            Some("0".into())
        );
    }
    core.stop();
}

/// P6-X24 (X23 review): a ledger read that fails (here a stored tx body
/// that no longer decodes) is a typed error from `tx_detail`, never a
/// panic (AGENTS rule 5: no panic on disk data); the GUI's export fails
/// with it. Red before: the API panicked ("tx_detail failed (ledger
/// data)").
#[tokio::test]
async fn tx_detail_on_a_damaged_ledger_row_is_a_typed_error() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("detail-damaged").await;
    let a = core.receive_address(None).await;
    let funding = synthetic_funding(&a, 100_000);
    feed_ledger(&dir, &funding, 10, Hash256::of(b"block-10"));
    assert!(
        core.tx_detail(funding.txid())
            .await
            .expect("reads")
            .is_some()
    );

    let db = WalletDb::open(ledger_path(&dir)).expect("open wallet db");
    let changed = db
        .conn()
        .execute(
            "UPDATE transactions SET raw = x'00' WHERE txid = ?1",
            [funding.txid().as_bytes().to_vec()],
        )
        .expect("damage the stored body");
    assert_eq!(changed, 1);
    drop(db);

    let res = core.tx_detail(funding.txid()).await;
    assert!(
        matches!(&res, Err(rl_core::api::CoreError::Other(m)) if m.contains("undecodable")),
        "a typed error, got {res:?}"
    );
    core.stop();
}

// ---------------------------------------------------------------------------
// no wallet

#[tokio::test]
async fn queries_without_a_wallet_read_empty_and_write_typed() {
    let _lock = lock().await;
    let core = start_no_wallet("nowallet").await;

    // No wallet reads as empty (three read rows have no error channel;
    // tx_detail's ledger errors are typed since P6-X24).
    assert!(core.history(HistoryQuery::default()).await.is_empty());
    assert!(matches!(
        core.tx_detail(Hash256::of(b"anything")).await,
        Ok(None)
    ));
    assert!(core.assets().await.is_empty());
    assert!(core.futures().await.is_empty());

    // The write row keeps its typed error.
    match core
        .set_settings(Settings {
            fee_rate_sats_per_vb: Some(3),
            paranoid: true,
            services: ServicesSettings::default(),
        })
        .await
    {
        Err(e) => assert!(matches!(e, rl_core::api::CoreError::NoWallet), "{e:?}"),
        Ok(()) => panic!("set_settings without a wallet must fail"),
    }
    core.stop();
}

/// P6-X36 (the owner, 11-26): a reward (coinbase) and a future each show in
/// their own balance — `maturing_sats` and `future_locked_sats`, no longer
/// one "locked" sum — and the reward is spendable only at 101 confirmations
/// (Core's wallet rule): at 100 it still matures and Send Max leaves it out
/// with a warning; at 101 it is confirmed and Max spends it.
#[tokio::test]
async fn a_reward_matures_at_101_confirmations_apart_from_futures() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("mature101").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let a = core.receive_address(None).await;
    let b = core.receive_address(None).await;
    let c = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_funding(&a, 100_000),
        10,
        Hash256::of(b"m-10"),
    );
    // A future locked for 1,000 blocks.
    feed_ledger(
        &dir,
        &future_tx(&b, 40_000, 1_000, -1),
        11,
        Hash256::of(b"m-11"),
    );
    // A reward mined at 12 (tip 12: 1 confirmation).
    let reward = RawTx {
        version: 1,
        tx_type: 5,
        inputs: vec![],
        outputs: vec![TxOut {
            value: 60_000,
            script: p2pkh_script(&c),
        }],
        nlocktime: 0,
        extra_payload: vec![],
    };
    feed_ledger(&dir, &reward, 12, Hash256::of(b"m-12"));

    let balances = || core.snapshot().balances;
    let b0 = balances();
    assert_eq!(
        (
            b0.confirmed_sats,
            b0.unconfirmed_sats,
            b0.future_locked_sats,
            b0.maturing_sats
        ),
        (100_000, 0, 40_000, 60_000),
        "the reward and the future each in their own bucket"
    );

    let cr = &core;
    let max = move || async move {
        cr.draft_send(SendRequest {
            to: stranger(0xCD),
            amount: SendAmount::Max,
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .unwrap_or_else(|e| panic!("draft_send Max: {e}"))
    };

    let fixed = move |sats: u64| async move {
        cr.draft_send(SendRequest {
            to: stranger(0xCD),
            amount: SendAmount::Sats(sats),
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
    };

    // Tip 111: (111 + 1) − 12 = 100 confirmations — still maturing.
    advance_tip(&dir, 111);
    let b100 = balances();
    assert_eq!(
        (
            b100.confirmed_sats,
            b100.maturing_sats,
            b100.future_locked_sats
        ),
        (100_000, 60_000, 40_000),
        "100 confirmations: the reward still matures"
    );
    // P6-X36-R: a fixed amount only the reward could fund (120,000 of
    // 100,000 spendable + the 60,000 reward) is refused at 100
    // confirmations.
    match fixed(120_000).await {
        Err(rl_core::api::CoreError::InsufficientFunds { available_sats, .. }) => {
            assert_eq!(available_sats, 100_000, "the reward is not counted");
        }
        other => panic!("100 confirmations: expected InsufficientFunds, got {other:?}"),
    }
    let d = max().await;
    assert_eq!(d.inputs.len(), 1, "Max leaves the reward out: {d:?}");
    let amount = d.outputs[0].value_sats.expect("the Max amount");
    assert_eq!(amount + d.miner_fee_sats, 100_000);
    assert!(
        d.warnings.iter().any(|w| w.contains("immature")),
        "a warning names the reward: {d:?}"
    );

    // Tip 112: 101 confirmations — spendable, Available, Max spends it.
    advance_tip(&dir, 112);
    let b101 = balances();
    assert_eq!(
        (
            b101.confirmed_sats,
            b101.maturing_sats,
            b101.future_locked_sats
        ),
        (160_000, 0, 40_000),
        "101 confirmations: the reward is confirmed"
    );
    let d = fixed(120_000)
        .await
        .unwrap_or_else(|e| panic!("101 confirmations: the same send drafts: {e}"));
    assert_eq!(d.inputs.len(), 2, "the reward funds it: {d:?}");
    let d = max().await;
    assert_eq!(d.inputs.len(), 2, "Max spends the reward too: {d:?}");
    let amount = d.outputs[0].value_sats.expect("the Max amount");
    assert_eq!(amount + d.miner_fee_sats, 160_000);
    core.stop();
}
