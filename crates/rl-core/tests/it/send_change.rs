//! P3-B4-11 acceptance: never re-spend, keep the change, real balance.
//!
//! Four tests, each red on the pre-fix tree:
//! 1. `spent_coins_are_never_selected` — a coin a later tx already spent is
//!    never selected by `draft_send` (`Ledger::utxos()` keeps spent rows for
//!    the watch; `Coin::from` drops `spent_by`, so the filter lives in
//!    `draft_send`).
//! 2. `change_is_recorded_and_spendable` — confirm persists the change
//!    address BEFORE broadcast (an `addresses` row + counter bump + gap
//!    mark), so the mined change comes back as a spendable coin; a one-shot
//!    `Core::snapshot` reports the ledger balance (no events emitted).
//! 3. `restored_wallet_sees_the_change` — a wallet restored from the same
//!    words has no `addresses` rows; the scan's `mark_paid` callback writes
//!    them (item 4), and the mined change is recorded on delivery.
//! 4. `own_broadcast_holds_its_inputs_until_mined` (Fable F7) — our own
//!    broadcast marks its inputs spent immediately: with no mining, the
//!    balance counts only the change (not the spent coin plus change), and
//!    a second draft's inputs are disjoint from the first tx's.
//!
//! `Core` keeps one process-wide runtime slot, so every test takes the
//! live lock (send.rs pattern) and shuts its cores down. No network: a
//! capturing broadcaster stands in for the node.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rl_core::api::{
    Core, CoreConfig, CoreError, CreateWallet, RestoreSource, RestoreWallet, SecretString,
    SendAmount, SendRequest,
};
use rl_core::broadcast::Broadcaster;
use rl_core::spv::{RuntimeWatch, WalletWatch};
use rl_core::{Address, Chain, Params};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_wallet::ledger::{Ledger, LedgerEvent};

/// One RTM in satoshi.
const RTM: u64 = 100_000_000;

/// One `Core` runtime per process, and a test that panics mid-way would
/// otherwise leak its runtime into the next test (`Core::start` refuses a
/// busy slot). So every test runs under one registry: the `Core` handle
/// lives in a static slot, the guard is held for the whole test body
/// (that IS the serialization), and each test shuts any core down that a
/// previous test left running or leaked on panic.
static SLOT: std::sync::OnceLock<tokio::sync::Mutex<Option<Core>>> = std::sync::OnceLock::new();

fn fresh_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!(
        "rl-send-change-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Start a Core on a fresh temp data dir and create the wallet; returns
/// the registry guard (held for the whole test — it is the live lock),
/// the data dir, and the words (which come back exactly once, on creation).
async fn start_wallet(
    tag: &str,
) -> (
    tokio::sync::MutexGuard<'static, Option<Core>>,
    PathBuf,
    Vec<String>,
) {
    let mut guard = SLOT
        .get_or_init(|| tokio::sync::Mutex::new(None))
        .lock()
        .await;
    // Clean up whatever the previous test left running or leaked.
    if let Some(prev) = guard.take() {
        prev.shutdown().await;
    }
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
    let info = core
        .create_wallet(CreateWallet {
            name: "w".into(),
            password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
            passphrase: None,
        })
        .await
        .unwrap_or_else(|e| panic!("create_wallet: {e}"));
    let words = info
        .words
        .clone()
        .unwrap_or_else(|| panic!("create_wallet returned no words"));
    *guard = Some(core);
    (guard, dir, words)
}

/// End-of-test cleanup: take the core out and shut it down.
async fn release(guard: &mut tokio::sync::MutexGuard<'static, Option<Core>>) {
    if let Some(core) = guard.take() {
        let _ = core.shutdown().await;
    }
}

/// The wallet's ledger file (B1 layout: `<data>/<chain>/wallets/<name>.sqlite`).
fn ledger_path(data_dir: &Path) -> PathBuf {
    data_dir.join("regtest").join("wallets").join("w.sqlite")
}

/// A synthetic funding tx paying `addr` (P2PKH) — feeds the ledger without
/// a node.
fn synthetic_funding(addr: &Address, amount_sats: u64) -> RawTx {
    p2pkh_tx(
        addr,
        amount_sats,
        OutPoint {
            txid: Hash256::ZERO,
            vout: 0,
        },
    )
}

/// A synthetic spend consuming `prev_out` and paying `addr` (P2PKH).
/// Unsigned: the ledger marks inputs spent without verifying signatures.
fn synthetic_spend(prev_out: OutPoint, addr: &Address, amount_sats: u64) -> RawTx {
    p2pkh_tx(addr, amount_sats, prev_out)
}

fn p2pkh_tx(addr: &Address, amount_sats: u64, prev_out: OutPoint) -> RawTx {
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
            prev_out,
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

/// A foreign P2PKH address (nobody's ours).
fn foreign_addr() -> Address {
    Address::p2pkh(Hash160::of(&[0xABu8; 20]))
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
    ledger
        .apply(&LedgerEvent::Tip {
            height,
            pow_verified_through: height,
            chainlocked_height: None,
        })
        .unwrap_or_else(|e| panic!("apply Tip: {e}"));
}

/// The p2pkh hash160 of `addr` (P2PKH-only test addresses).
fn p2pkh_hash160(addr: &Address) -> Hash160 {
    match addr {
        Address::P2pkh(h) => *h,
        other => panic!("P2PKH-only test: {other:?}"),
    }
}

/// The `addresses` row `(chain, index)` in the wallet db, if any.
fn address_row(data_dir: &Path, chain: i64, index: u32) -> Option<String> {
    let path = ledger_path(data_dir);
    let ledger = Ledger::open(&path, Params::REGTEST).expect("ledger open");
    ledger
        .db()
        .conn()
        .query_row(
            "SELECT address FROM addresses\n             WHERE account = 0 AND chain = ?1 AND derivation_index = ?2",
            rusqlite::params![chain, index as i64],
            |r| r.get::<_, String>(0),
        )
        .ok()
}

/// A broadcaster that captures every broadcast tx and resolves with its
/// txid immediately — the node stand-in for unit tests.
#[derive(Default)]
struct Capture {
    last: Mutex<Option<RawTx>>,
}

impl Broadcaster for Capture {
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> Pin<Box<dyn Future<Output = Result<Txid, CoreError>> + Send + 'a>> {
        let id = tx.txid();
        *self.last.lock().unwrap() = Some(tx.clone());
        Box::pin(async move { Ok(id) })
    }
}

fn pw() -> SecretString {
    SecretString::new("Kp4!zW9#mQ2x".to_string())
}

fn send_req(to: Address, amount_sats: u64) -> SendRequest {
    SendRequest {
        to,
        amount: SendAmount::Sats(amount_sats),
        label: None,
        fee_rate_sats_per_vb: None,
        future: None,
    }
}

// ---------------------------------------------------------------------------
// 1 — spent coins are never selected

#[tokio::test]
async fn spent_coins_are_never_selected() {
    let (mut guard, dir, _words) = start_wallet("spent").await;
    let core = guard.as_ref().unwrap();
    core.unlock(pw()).await.unwrap();
    let addr = core.receive_address(None).await;
    let funding = synthetic_funding(&addr, RTM);
    feed_ledger(&dir, &funding, 100, Hash256::of(b"synthetic-block"));
    // A later tx consumed the only coin (mined at height 101): the ledger
    // keeps the row for history, marked `spent_by`.
    let spend = synthetic_spend(
        OutPoint {
            txid: funding.txid(),
            vout: 0,
        },
        &foreign_addr(),
        RTM,
    );
    feed_ledger(&dir, &spend, 101, Hash256::of(b"synthetic-block-2"));
    // The wallet must report zero spendable — not draft a double spend
    // (the old code selected the spent coin; Core stored the spend as an
    // orphan and `send` exited 3).
    let e = core
        .draft_send(send_req(foreign_addr(), 10_000_000))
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
    release(&mut guard).await;
}

// ---------------------------------------------------------------------------
// 2 — change is recorded and spendable; one-shot snapshot reads the ledger

#[tokio::test]
async fn change_is_recorded_and_spendable() {
    let (mut guard, dir, _words) = start_wallet("change").await;
    let core = guard.as_ref().unwrap();
    core.unlock(pw()).await.unwrap();
    let addr = core.receive_address(None).await; // external index 0
    let funding = synthetic_funding(&addr, 2 * RTM);
    feed_ledger(&dir, &funding, 100, Hash256::of(b"synthetic-block"));

    let cap = Arc::new(Capture::default());
    let broadcaster: Arc<dyn Broadcaster> = cap.clone();
    rl_core::set_broadcaster(broadcaster).unwrap();

    let draft = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap_or_else(|e| panic!("draft_send: {e}"));
    assert_eq!(draft.inputs.len(), 1, "one coin should fund the send");
    assert!(draft.miner_fee_sats > 0, "zero fee in draft");
    let change = 2 * RTM - RTM - draft.miner_fee_sats;

    let txid = core
        .confirm(draft.id, pw())
        .await
        .unwrap_or_else(|e| panic!("confirm: {e}"));
    let signed = cap
        .last
        .lock()
        .unwrap()
        .clone()
        .expect("broadcaster captured the signed tx");
    assert_eq!(signed.txid(), txid, "confirm returned the signed tx's id");
    assert_eq!(signed.outputs.len(), 2, "payment + change");
    assert_eq!(
        signed.outputs[1].value, change,
        "second output is the change"
    );

    // The change address was persisted BEFORE broadcast: an `addresses`
    // row at internal index 0, matching the change output exactly.
    let row = address_row(&dir, 1, 0)
        .expect("confirm must persist the change address row (internal index 0)");
    let change_addr = Address::parse(&row, &Params::REGTEST)
        .unwrap_or_else(|e| panic!("change row does not parse: {e}"));
    let h = p2pkh_hash160(&change_addr);
    let mut want_script = vec![0x76u8, 0xa9, 0x14];
    want_script.extend_from_slice(h.as_bytes());
    want_script.push(0x88);
    want_script.push(0xac);
    assert_eq!(signed.outputs[1].script, want_script, "row ≠ change output");

    // Mine the send (height 101): the input is spent, the change recorded.
    feed_ledger(&dir, &signed, 101, Hash256::of(b"synthetic-block-2"));
    let ledger = Ledger::open(ledger_path(&dir), Params::REGTEST).expect("ledger open");
    let utxos = ledger.utxos().unwrap_or_else(|e| panic!("utxos: {e}"));
    let funding_view = utxos
        .iter()
        .find(|v| v.txid == funding.txid())
        .expect("funding coin row");
    assert!(
        funding_view.spent_by.is_some(),
        "funding coin must be spent"
    );
    let change_view = utxos
        .iter()
        .find(|v| v.txid == txid && v.vout == 1)
        .unwrap_or_else(|| {
            panic!(
                "change coin missing from the ledger: {:?}",
                utxos
                    .iter()
                    .map(|v| (v.txid.to_string(), v.vout))
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(change_view.amount_sat, change);
    assert!(change_view.spent_by.is_none(), "the change is unspent");

    // The change is spendable: a second send selects it (the only
    // spendable coin left).
    let draft2 = core
        .draft_send(send_req(foreign_addr(), change / 2))
        .await
        .unwrap_or_else(|e| panic!("second draft_send: {e}"));
    assert_eq!(
        draft2.inputs.len(),
        1,
        "the change coin funds the second send"
    );

    // One-shot balance (item 5): no events were emitted in this process,
    // so the event cache alone would print 0 — the ledger is the source
    // of truth.
    assert_eq!(
        core.snapshot().balances.confirmed_sats,
        change,
        "snapshot must read the ledger's confirmed balance"
    );
    release(&mut guard).await;
}

// ---------------------------------------------------------------------------
// 3 — a restored wallet sees the change

#[tokio::test]
async fn restored_wallet_sees_the_change() {
    // Wallet A: create, fund, send (change), mine.
    let (mut guard, dir_a, words) = start_wallet("restore-a").await;
    let core_a = guard.as_ref().unwrap();
    core_a.unlock(pw()).await.unwrap();
    let addr = core_a.receive_address(None).await; // external index 0
    let funding = synthetic_funding(&addr, 2 * RTM);
    feed_ledger(&dir_a, &funding, 100, Hash256::of(b"synthetic-block"));
    let cap = Arc::new(Capture::default());
    let broadcaster: Arc<dyn Broadcaster> = cap.clone();
    rl_core::set_broadcaster(broadcaster).unwrap();
    let draft = core_a
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap_or_else(|e| panic!("draft_send: {e}"));
    let txid = core_a
        .confirm(draft.id, pw())
        .await
        .unwrap_or_else(|e| panic!("confirm: {e}"));
    let signed = cap
        .last
        .lock()
        .unwrap()
        .clone()
        .expect("captured signed tx");
    feed_ledger(&dir_a, &signed, 101, Hash256::of(b"synthetic-block-2"));
    let change = 2 * RTM - RTM - draft.miner_fee_sats;
    release(&mut guard).await;

    // Wallet B: the same words restored into a fresh data dir — no
    // `addresses` rows of its own.
    let dir_b = fresh_dir("restore-b");
    let core_b = Core::start(CoreConfig {
        data_dir: dir_b.clone(),
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: vec![],
        paranoid: false,
    })
    .unwrap_or_else(|e| panic!("Core::start B: {e}"));
    *guard = Some(core_b);
    let core_b = guard.as_ref().unwrap();
    core_b
        .restore_wallet(RestoreWallet {
            name: "w".into(),
            password: pw(),
            source: RestoreSource::Mnemonic {
                words: words.join(" "),
                passphrase: None,
            },
            birthday: None,
        })
        .await
        .unwrap_or_else(|e| panic!("restore_wallet: {e}"));

    // The scan pass tells the runtime which of its addresses were paid
    // (`mark_paid`); with P3-B4-11 that persists the `addresses` rows the
    // restored wallet has none of yet.
    let change_row = address_row(&dir_a, 1, 0).expect("wallet A persisted its change address row");
    let change_addr = Address::parse(&change_row, &Params::REGTEST).expect("change row parses");
    let watch = RuntimeWatch;
    watch
        .mark_paid(&p2pkh_hash160(&addr))
        .expect("mark_paid funding address");
    watch
        .mark_paid(&p2pkh_hash160(&change_addr))
        .expect("mark_paid change address");

    // Deliver the mined txs to the restored wallet's ledger (what the
    // scan's second pass does once the rows exist).
    feed_ledger(&dir_b, &funding, 100, Hash256::of(b"synthetic-block"));
    feed_ledger(&dir_b, &signed, 101, Hash256::of(b"synthetic-block-2"));

    let ledger_b = Ledger::open(ledger_path(&dir_b), Params::REGTEST).expect("ledger B open");
    let utxos = ledger_b.utxos().unwrap_or_else(|e| panic!("utxos B: {e}"));
    let change_view = utxos
        .iter()
        .find(|v| v.txid == txid && v.vout == 1)
        .unwrap_or_else(|| {
            panic!(
                "the restored wallet never recorded the change: {:?}",
                utxos
                    .iter()
                    .map(|v| (v.txid.to_string(), v.vout))
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(change_view.amount_sat, change);
    assert!(
        change_view.spent_by.is_none(),
        "the restored change is unspent"
    );
    let bal = ledger_b
        .balances()
        .unwrap_or_else(|e| panic!("balances B: {e}"));
    assert_eq!(
        bal.available, change,
        "the restored wallet's spendable balance is exactly the change"
    );
    // And a one-shot `rl-cli balance` on the restored wallet (item 5).
    assert_eq!(
        core_b.snapshot().balances.confirmed_sats,
        change,
        "snapshot must read the restored ledger's balance"
    );
    release(&mut guard).await;
}

// ---------------------------------------------------------------------------
// 4 — own broadcast holds its inputs until mined (Fable F7)

#[tokio::test]
async fn own_broadcast_holds_its_inputs_until_mined() {
    let (mut guard, dir, _words) = start_wallet("hold").await;
    let core = guard.as_ref().unwrap();
    core.unlock(pw()).await.unwrap();
    let addr = core.receive_address(None).await; // external index 0
    // Fund with 1 RTM (mined at height 100).
    let funding = synthetic_funding(&addr, RTM);
    feed_ledger(&dir, &funding, 100, Hash256::of(b"synthetic-block"));

    let cap = Arc::new(Capture::default());
    let broadcaster: Arc<dyn Broadcaster> = cap.clone();
    rl_core::set_broadcaster(broadcaster).unwrap();

    // Send 0.5 RTM and let NOTHING mine it.
    let draft = core
        .draft_send(send_req(foreign_addr(), RTM / 2))
        .await
        .unwrap_or_else(|e| panic!("draft_send: {e}"));
    assert_eq!(draft.inputs.len(), 1, "the funded coin funds the send");
    assert_eq!(
        draft.inputs[0].address,
        Some(addr),
        "the first send consumed the funding coin"
    );
    let txid = core
        .confirm(draft.id, pw())
        .await
        .unwrap_or_else(|e| panic!("confirm: {e}"));
    let signed = cap
        .last
        .lock()
        .unwrap()
        .clone()
        .expect("broadcaster captured the signed tx");
    assert_eq!(signed.txid(), txid, "confirm returned the signed tx's id");

    // This test core is B3-2-only (no SPV side), so its broadcaster is the
    // raw Capture, not the [`rl_core::RecordingBroadcaster`] that would
    // record the `OwnBroadcast` ledger fact (spv.rs `ensure_spv` wraps only
    // when an SPV side is wired). Apply the fact exactly as the offline
    // path does (P3-B4-9 item 4: write the row straight to the wallet db)
    // before anything else reads the balance.
    {
        let mut ledger = Ledger::open(ledger_path(&dir), Params::REGTEST)
            .unwrap_or_else(|e| panic!("ledger open: {e}"));
        ledger
            .apply(&LedgerEvent::OwnBroadcast { tx: signed.clone() })
            .unwrap_or_else(|e| panic!("apply OwnBroadcast: {e}"));
    }

    // No block arrived. The broadcast holds its input: the balance counts
    // only the change — NOT the spent coin plus the change (F7: pre-fix
    // the coin stayed unspent in the ledger until the block landed, so a
    // second send selected it again and was rejected).
    let fee = RTM - signed.outputs.iter().map(|o| o.value).sum::<u64>();
    assert_eq!(
        fee, draft.miner_fee_sats,
        "the signed tx pays the draft's fee"
    );
    let change = RTM / 2 - fee;
    let snap = core.snapshot();
    assert_eq!(
        snap.balances.confirmed_sats, change,
        "the balance must not double-count the held coin (F7)"
    );
    assert_eq!(
        snap.balances.unconfirmed_sats, 0,
        "no other pending coins exist"
    );

    // A second draft must not re-select the held coin: its inputs are
    // disjoint from the first tx's (it can only use the change).
    let draft2 = core
        .draft_send(send_req(foreign_addr(), 10_000_000))
        .await
        .unwrap_or_else(|e| panic!("second draft_send: {e}"));
    assert_eq!(
        draft2.inputs.len(),
        1,
        "the change coin funds the second draft"
    );
    let change_row = address_row(&dir, 1, 0)
        .expect("confirm must persist the change address row (internal index 0)");
    let change_addr = Address::parse(&change_row, &Params::REGTEST)
        .unwrap_or_else(|e| panic!("change row does not parse: {e}"));
    assert_eq!(
        draft2.inputs[0].address,
        Some(change_addr),
        "the second draft must use the change, disjoint from the first tx"
    );
    assert_ne!(
        draft2.inputs[0].address, draft.inputs[0].address,
        "the drafts' inputs must be disjoint"
    );
    release(&mut guard).await;
}

// ---------------------------------------------------------------------------
// Fable F13 — drafts expire and are re-checked; one unlock per send

/// The first free internal index per the persisted state — what
/// `next_internal_index` computes (max(counter, highest stored index + 1)).
fn internal_base_index(data_dir: &Path) -> u32 {
    let db =
        rl_store::WalletDb::open(ledger_path(data_dir)).unwrap_or_else(|e| panic!("open db: {e}"));
    let counter = db
        .settings_get("counter/0/internal")
        .ok()
        .flatten()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    let max_index: Option<i64> = db
        .conn()
        .query_row(
            "SELECT MAX(derivation_index) FROM addresses WHERE account = 0 AND chain = 1",
            [],
            |r| r.get(0),
        )
        .ok();
    std::cmp::max(
        counter,
        max_index.map(|m| (m as u32).saturating_add(1)).unwrap_or(0),
    )
}

/// A draft's change address (the last output when a change output was
/// built; a full spend has none).
fn change_output_addr(d: &rl_core::api::Draft) -> Option<Address> {
    d.outputs.last().and_then(|o| o.address.clone())
}

/// F13: a draft whose input was spent meanwhile (by a later mined tx) is
/// refused when confirmed — `prepare_confirm` re-reads the ledger before
/// signing, and every input must still be selectable.
#[tokio::test]
async fn stale_input_is_refused() {
    let (mut guard, dir, _words) = start_wallet("stale").await;
    let core = guard.as_ref().unwrap();
    core.unlock(pw()).await.unwrap();
    let addr = core.receive_address(None).await;
    let funding = synthetic_funding(&addr, RTM);
    feed_ledger(&dir, &funding, 100, Hash256::of(b"synthetic-block"));

    let cap = Arc::new(Capture::default());
    rl_core::set_broadcaster(cap.clone()).unwrap();

    // Build the draft, then have the coin it spends spent by a later mined
    // tx — the input moved out from under the pending draft.
    let draft = core
        .draft_send(send_req(foreign_addr(), RTM / 2))
        .await
        .unwrap_or_else(|e| panic!("draft_send: {e}"));
    let spend = synthetic_spend(
        OutPoint {
            txid: funding.txid(),
            vout: 0,
        },
        &foreign_addr(),
        RTM,
    );
    feed_ledger(&dir, &spend, 101, Hash256::of(b"synthetic-block-2"));

    // The re-read before signing must refuse the draft (F13): its input is
    // no longer selectable.
    let e = core.confirm(draft.id, pw()).await.unwrap_err();
    assert!(
        matches!(&e, CoreError::Other(m) if m == "draft is stale: inputs changed"),
        "a draft whose input was spent meanwhile must be refused: {e:?}"
    );
    // A stale draft is dropped, never kept: it can never become valid, so
    // a second confirm finds no draft at all (its reserved change index is
    // released with it).
    let e2 = core.confirm(draft.id, pw()).await.unwrap_err();
    assert!(
        matches!(e2, CoreError::UnknownDraft),
        "a stale draft must be dropped, not kept: {e2:?}"
    );
    release(&mut guard).await;
}

/// F13: two drafts made before either confirm get different change
/// indexes — the index is reserved per draft in memory (the persisted
/// counter only advances on confirm), and confirming both persists rows
/// at exactly the two reserved indexes.
#[tokio::test]
async fn two_drafts_get_different_change_indexes() {
    let (mut guard, dir, _words) = start_wallet("two-drafts").await;
    let core = guard.as_ref().unwrap();
    core.unlock(pw()).await.unwrap();
    let addr = core.receive_address(None).await;
    let funding = synthetic_funding(&addr, 2 * RTM);
    feed_ledger(&dir, &funding, 100, Hash256::of(b"synthetic-block"));

    let cap = Arc::new(Capture::default());
    rl_core::set_broadcaster(cap.clone()).unwrap();

    // The first free internal index for the fresh wallet (the base both
    // drafts start from — nothing is persisted yet).
    let base = internal_base_index(&dir);

    // Two drafts before either confirm: the same coin, both with change.
    // Pre-F13 both took the same change index (the counter only advances
    // on confirm).
    let d1 = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap_or_else(|e| panic!("draft 1: {e}"));
    let d2 = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap_or_else(|e| panic!("draft 2: {e}"));
    let ch1 = change_output_addr(&d1).expect("draft 1 has a change output");
    let ch2 = change_output_addr(&d2).expect("draft 2 has a change output");
    assert_ne!(
        ch1, ch2,
        "two drafts made before a confirm must not share a change index"
    );

    // Confirming both persists the change rows at exactly `base` and
    // `base + 1`, and bumps the counter past both.
    let t1 = core
        .confirm(d1.id, pw())
        .await
        .unwrap_or_else(|e| panic!("confirm 1: {e}"));
    let t2 = core
        .confirm(d2.id, pw())
        .await
        .unwrap_or_else(|e| panic!("confirm 2: {e}"));
    assert_ne!(t1, t2, "two confirmed sends are two txs");
    let row1 = address_row(&dir, 1, base)
        .expect("confirm 1 persists the change row at the first reserved index");
    let row2 = address_row(&dir, 1, base + 1)
        .expect("confirm 2 persists the change row at the next reserved index");
    assert_eq!(
        Address::parse(&row1, &Params::REGTEST).unwrap(),
        ch1,
        "the persisted change row is the reserved one"
    );
    assert_eq!(
        Address::parse(&row2, &Params::REGTEST).unwrap(),
        ch2,
        "the persisted change row is the reserved one"
    );
    assert!(
        address_row(&dir, 1, base + 2).is_none(),
        "no change row exists beyond the two confirmed changes"
    );
    release(&mut guard).await;
}

/// Test-only KDF cost profile (the memory ceiling, one pass): the
/// production profile (t = 3) would make every KDF run in this test take
/// several seconds, blowing the counting window. The production constants
/// stay untouched; B1's decode path uses the parameters recorded in the
/// blob.
const TEST_KDF: rl_store::vault::KdfParams = rl_store::vault::KdfParams {
    m_kib: 262_144,
    t: 1,
    p: 1,
};

/// F13 (the counting test): one KDF run per send. `Core::confirm` unlocks
/// once and `prepare_confirm` reuses the loaded keychain — pre-F13 the same
/// send ran Argon2id three times (the CLI unlock, `confirm`'s unlock,
/// `prepare_confirm`'s redundant unlock). The confirm's wall time is
/// checked against a measured baseline for exactly one vault load.
#[tokio::test]
async fn one_kdf_run_per_send() {
    let (mut guard, dir, words) = start_wallet("kdf-count").await;
    let core = guard.as_ref().unwrap();

    // Re-store the vault under the test cost profile so the counting
    // window stays under a minute.
    {
        let db =
            rl_store::WalletDb::open(ledger_path(&dir)).unwrap_or_else(|e| panic!("open db: {e}"));
        let secrets = rl_store::VaultSecrets::new(words.join(" "), "", Vec::new());
        db.store_vault_with_params(b"Kp4!zW9#mQ2x", &secrets, &TEST_KDF)
            .unwrap_or_else(|e| panic!("re-store vault: {e}"));
    }

    // Baseline: the median cost of one vault load (one KDF run) under
    // this profile.
    let mut runs = Vec::new();
    for _ in 0..3 {
        let db =
            rl_store::WalletDb::open(ledger_path(&dir)).unwrap_or_else(|e| panic!("open db: {e}"));
        let t0 = Instant::now();
        db.load_vault(b"Kp4!zW9#mQ2x")
            .unwrap_or_else(|e| panic!("load_vault: {e}"));
        runs.push(t0.elapsed().as_secs_f64());
    }
    runs.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mu = runs[1];

    // One send: unlock + draft, then a confirm. (Before P6-V17a this test
    // locked the vault first. A lock now drops every draft — finding 011:
    // a draft made before a lock is never confirmable after it — and
    // `confirm` opens the vault with the password whether or not the
    // wallet is unlocked, so the one KDF run measured below is the same.)
    core.unlock(pw()).await.unwrap();
    let addr = core.receive_address(None).await;
    let funding = synthetic_funding(&addr, 3 * RTM);
    feed_ledger(&dir, &funding, 100, Hash256::of(b"synthetic-block"));
    let cap = Arc::new(Capture::default());
    rl_core::set_broadcaster(cap.clone()).unwrap();
    let draft = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap_or_else(|e| panic!("draft_send: {e}"));
    let t0 = Instant::now();
    let txid = core
        .confirm(draft.id, pw())
        .await
        .unwrap_or_else(|e| panic!("confirm: {e}"));
    let elapsed = t0.elapsed().as_secs_f64();
    let signed = cap
        .last
        .lock()
        .unwrap()
        .clone()
        .expect("broadcaster captured the signed tx");
    assert_eq!(signed.txid(), txid, "confirm returned the signed tx's id");

    // Exactly one KDF run: between half the baseline and 1.5× the baseline.
    // A re-added unlock inside prepare_confirm roughly doubles the cost.
    assert!(
        elapsed > mu * 0.5,
        "confirm ran fewer than one KDF run ({elapsed:.0} ms vs baseline {mu:.0} ms)"
    );
    assert!(
        elapsed < mu * 1.5,
        "confirm ran more than one KDF run ({elapsed:.0} ms >= 1.5× baseline {mu:.0} ms)"
    );

    // The vault key stays unlocked across the call, as before: a further
    // draft signs without another explicit unlock (the own change coin
    // from the confirmed send funds it).
    let d2 = core
        .draft_send(send_req(foreign_addr(), RTM / 2))
        .await
        .unwrap_or_else(|e| panic!("post-confirm draft must find the vault unlocked: {e}"));
    assert_eq!(
        d2.inputs.len(),
        1,
        "the own change coin funds the post-confirm draft"
    );
    release(&mut guard).await;
}
