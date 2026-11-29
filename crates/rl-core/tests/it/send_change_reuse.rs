//! P6-V33 acceptance (finding 073 and addendum 1 addition G).
//!
//! 1. `failed_sends_reuse_one_change_address` — twenty-one confirms whose
//!    broadcast fails, then one that succeeds: the success pays its change
//!    to internal index 0 (the first change address never paid), not 21; a
//!    later draft never gets that paid address again; a restore from the
//!    words finds the change.
//! 2. `out_of_order_confirms_keep_the_counter` — two drafts confirmed out
//!    of order leave `counter/0/internal` at 2, not 1.
//! 3. `crash_after_the_row_write_keeps_the_change_watched` — the change row
//!    is written before the broadcast: a send that never went out, then a
//!    restart, still has the address in the ledger and the watch set, and a
//!    coin later paid to it is recorded.
//! 4. `two_confirms_sharing_a_coin_sign_once` — a second confirm of a draft
//!    that shares a coin with a confirm still in flight is refused before
//!    it is signed: the broadcaster sees exactly one transaction.
//!
//! 5. `a_confirm_in_flight_cannot_be_confirmed_again` (P6-V33-R) — a second
//!    confirm of the SAME draft while its broadcast is in flight is
//!    `UnknownDraft`, and nothing is signed twice.
//!
//! 6. `a_fee_refusal_redrafts_at_priority_over_the_same_inputs` (P6-V06,
//!    finding 004) — a send the network refuses for its fee ("min relay fee
//!    not met") re-drafts at Priority over EXACTLY the refused
//!    transaction's inputs, in order, same recipient and amount, fee = size
//!    × 2; nothing goes out before the re-draft is confirmed; single use.
//! 7. `no_priority_redraft_without_the_same_inputs` (P6-V06) — no re-draft
//!    after a non-fee refusal, for a Max send, for a send already at
//!    Priority, or while a send in flight holds an
//!    input (V33's hold is never released for it); and
//!    `no_priority_redraft_when_an_input_is_spent` — nor when an input of
//!    the refused send was spent since (never a substitute coin).
//!
//! 8. `x78_*` (P6-X78, option C) — for 48 h after a send two peers refused,
//!    every new send spends a coin of it (fixed, fee-included, Priority and
//!    Max; after a restart; a coin of EACH refused send), says so on the
//!    review sheet, and a draft made before the refusal without such a coin
//!    is stale at confirm; after 48 h, after a send that never reached a
//!    peer, or after an accepted send, the free pick is unchanged.
//!
//! `Core` keeps one process-wide runtime slot: every test holds this file's
//! slot for its whole body (send_change.rs pattern) and the gate runs the
//! `it` binary single-threaded.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rl_core::api::{
    Core, CoreConfig, CoreError, CreateWallet, HistoryQuery, RestoreSource, RestoreWallet,
    SecretString, SendAmount, SendRequest,
};
use rl_core::broadcast::Broadcaster;
use rl_core::spv::{RuntimeWatch, WalletWatch};
use rl_core::{Address, Chain, Params};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_wallet::ledger::{Ledger, LedgerEvent, TxStatus};

/// One RTM in satoshi.
const RTM: u64 = 100_000_000;

static SLOT: std::sync::OnceLock<tokio::sync::Mutex<Option<Core>>> = std::sync::OnceLock::new();

fn fresh_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!(
        "rl-change-reuse-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn cfg(dir: &Path) -> CoreConfig {
    CoreConfig {
        data_dir: dir.to_path_buf(),
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: vec![],
        paranoid: false,
    }
}

/// Start a Core on a fresh dir and create the wallet: the slot guard (held
/// for the whole test), the data dir and the words.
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
    if let Some(prev) = guard.take() {
        prev.shutdown().await;
    }
    let dir = fresh_dir(tag);
    let core = Core::start(cfg(&dir)).unwrap_or_else(|e| panic!("Core::start: {e}"));
    let info = core
        .create_wallet(CreateWallet {
            name: "w".into(),
            password: pw(),
            passphrase: None,
        })
        .await
        .unwrap_or_else(|e| panic!("create_wallet: {e}"));
    let words = info.words.clone().expect("create_wallet returns the words");
    *guard = Some(core);
    (guard, dir, words)
}

async fn release(guard: &mut tokio::sync::MutexGuard<'static, Option<Core>>) {
    if let Some(core) = guard.take() {
        let _ = core.shutdown().await;
    }
}

fn ledger_path(data_dir: &Path) -> PathBuf {
    data_dir.join("regtest").join("wallets").join("w.sqlite")
}

fn p2pkh_script(addr: &Address) -> Vec<u8> {
    let h = p2pkh_hash160(addr);
    let mut script = vec![0x76u8, 0xa9, 0x14];
    script.extend_from_slice(h.as_bytes());
    script.push(0x88);
    script.push(0xac);
    script
}

/// A synthetic tx paying `addr` (P2PKH), spending a made-up outpoint whose
/// `vout` makes each funding txid distinct.
fn funding(addr: &Address, amount_sats: u64, tag: u32) -> RawTx {
    RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: Hash256::ZERO,
                vout: tag,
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

fn foreign_addr() -> Address {
    Address::p2pkh(Hash160::of(&[0xABu8; 20]))
}

/// Record `tx` as mined at `height` (plus a tip covering it).
fn feed_ledger(data_dir: &Path, tx: &RawTx, height: u64, block_hash: Hash256) {
    let mut ledger = Ledger::open(ledger_path(data_dir), Params::REGTEST).expect("ledger open");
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

fn p2pkh_hash160(addr: &Address) -> Hash160 {
    match addr {
        Address::P2pkh(h) => *h,
        other => panic!("P2PKH-only test: {other:?}"),
    }
}

/// The internal (`chain = 1`) `addresses` row at `index`, parsed.
fn internal_row(data_dir: &Path, index: u32) -> Option<Address> {
    let ledger = Ledger::open(ledger_path(data_dir), Params::REGTEST).expect("ledger open");
    ledger
        .db()
        .conn()
        .query_row(
            "SELECT address FROM addresses\n             WHERE account = 0 AND chain = 1 AND derivation_index = ?1",
            rusqlite::params![index as i64],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .map(|s| Address::parse(&s, &Params::REGTEST).expect("row parses"))
}

/// The internal index of `addr`'s `addresses` row.
fn internal_index_of(data_dir: &Path, addr: &Address) -> Option<u32> {
    let ledger = Ledger::open(ledger_path(data_dir), Params::REGTEST).expect("ledger open");
    let s = addr.display(&Params::REGTEST);
    ledger
        .db()
        .conn()
        .query_row(
            "SELECT derivation_index FROM addresses\n             WHERE account = 0 AND chain = 1 AND address = ?1",
            rusqlite::params![s],
            |r| r.get::<_, i64>(0),
        )
        .ok()
        .map(|i| i as u32)
}

fn internal_counter(data_dir: &Path) -> Option<String> {
    let db = rl_store::WalletDb::open(ledger_path(data_dir)).expect("open db");
    db.settings_get("counter/0/internal").expect("settings_get")
}

fn pw() -> SecretString {
    // P6-V17 password rule (12+ characters) on create (P6-V24a merge).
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

fn change_of(d: &rl_core::api::Draft) -> Address {
    d.outputs
        .last()
        .and_then(|o| o.address.clone())
        .expect("the draft has a change output")
}

/// A broadcaster that fails while `fail` is set and otherwise resolves
/// with the txid; counts every call.
#[derive(Default)]
struct Switch {
    fail: AtomicBool,
    calls: AtomicUsize,
    last: Mutex<Option<RawTx>>,
}

impl Broadcaster for Switch {
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> Pin<Box<dyn Future<Output = Result<Txid, CoreError>> + Send + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let fail = self.fail.load(Ordering::SeqCst);
        *self.last.lock().unwrap() = Some(tx.clone());
        let id = tx.txid();
        Box::pin(async move {
            if fail {
                Err(CoreError::Other("no peer accepted the transaction".into()))
            } else {
                Ok(id)
            }
        })
    }
}

/// A broadcaster whose FIRST call stays in flight until `open` is
/// notified (it signals `entered` first); later calls resolve at once.
#[derive(Default)]
struct Gate {
    entered: tokio::sync::Notify,
    open: tokio::sync::Notify,
    calls: AtomicUsize,
}

impl Gate {
    /// Wait until the first broadcast is in flight. A confirm that fails
    /// BEFORE its broadcast never gets there: fail then, never hang
    /// (P6-V33-R: this wait had no limit, and a red run sat for hours).
    async fn in_flight(&self) {
        tokio::time::timeout(std::time::Duration::from_secs(60), self.entered.notified())
            .await
            .expect("the first confirm never reached the broadcaster");
    }
}

impl Broadcaster for Gate {
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> Pin<Box<dyn Future<Output = Result<Txid, CoreError>> + Send + 'a>> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let id = tx.txid();
        Box::pin(async move {
            if n == 0 {
                self.entered.notify_one();
                self.open.notified().await;
            }
            Ok(id)
        })
    }
}

// ---------------------------------------------------------------------------

#[tokio::test]
async fn failed_sends_reuse_one_change_address() {
    let (mut guard, dir, words) = start_wallet("failed").await;
    let core = guard.as_ref().unwrap();
    core.unlock(pw()).await.unwrap();
    let addr = core.receive_address(None).await;
    let coin_a = funding(&addr, 2 * RTM, 0);
    let coin_b = funding(&addr, 3 * RTM, 1);
    feed_ledger(&dir, &coin_a, 100, Hash256::of(b"reuse-block-1"));
    feed_ledger(&dir, &coin_b, 101, Hash256::of(b"reuse-block-2"));

    // The production wrapper: the own broadcast is recorded before it goes
    // out (its change row is "paid" at once, P6-X01); a failure undoes the
    // record, so nothing stays.
    let sw = Arc::new(Switch::default());
    sw.fail.store(true, Ordering::SeqCst);
    rl_core::set_broadcaster(Arc::new(rl_core::RecordingBroadcaster::new(sw.clone()))).unwrap();

    for i in 0..21 {
        let d = core
            .draft_send(send_req(foreign_addr(), RTM))
            .await
            .unwrap_or_else(|e| panic!("draft {i}: {e}"));
        let e = core.confirm(d.id, pw()).await.unwrap_err();
        assert!(
            matches!(&e, CoreError::Other(m) if m == "no peer accepted the transaction"),
            "confirm {i} fails at the broadcast: {e:?}"
        );
    }
    assert_eq!(sw.calls.load(Ordering::SeqCst), 21, "21 broadcasts tried");

    sw.fail.store(false, Ordering::SeqCst);
    let d = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap_or_else(|e| panic!("draft after the failures: {e}"));
    let change = change_of(&d);
    core.confirm(d.id, pw())
        .await
        .unwrap_or_else(|e| panic!("the successful confirm: {e}"));
    let idx = internal_index_of(&dir, &change).expect("the change row is persisted");
    assert!(
        idx <= 1,
        "after 21 failed sends the change goes to index 0 (at most 1), not {idx}"
    );

    // The paid address (the broadcast pays it, unconfirmed) is never handed
    // out again: the next draft (the other coin) takes a fresh index.
    let d2 = core
        .draft_send(send_req(foreign_addr(), RTM / 2))
        .await
        .unwrap_or_else(|e| panic!("draft after the success: {e}"));
    let change2 = change_of(&d2);
    assert_ne!(
        change2, change,
        "an address a broadcast transaction pays is never handed out again"
    );
    let signed = sw.last.lock().unwrap().clone().expect("captured signed tx");
    release(&mut guard).await;

    // A restore from the words finds the change inside its first window.
    let dir_b = fresh_dir("failed-restore");
    *guard = Some(Core::start(cfg(&dir_b)).unwrap_or_else(|e| panic!("Core::start B: {e}")));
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
    RuntimeWatch
        .mark_paid(&p2pkh_hash160(&change))
        .expect("mark_paid change");
    assert_eq!(
        internal_row(&dir_b, idx).as_ref(),
        Some(&change),
        "the restored wallet finds the change at index {idx}"
    );
    feed_ledger(&dir_b, &coin_a, 100, Hash256::of(b"reuse-block-1"));
    feed_ledger(&dir_b, &coin_b, 101, Hash256::of(b"reuse-block-2"));
    feed_ledger(&dir_b, &signed, 102, Hash256::of(b"reuse-block-3"));
    let ledger_b = Ledger::open(ledger_path(&dir_b), Params::REGTEST).expect("ledger B");
    let utxos = ledger_b.utxos().expect("utxos B");
    assert!(
        utxos.iter().any(|v| v.txid == signed.txid() && v.vout == 1),
        "the restored wallet records the change coin"
    );
    release(&mut guard).await;
}

#[tokio::test]
async fn out_of_order_confirms_keep_the_counter() {
    let (mut guard, dir, _words) = start_wallet("order").await;
    let core = guard.as_ref().unwrap();
    core.unlock(pw()).await.unwrap();
    let addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &funding(&addr, 2 * RTM, 0),
        100,
        Hash256::of(b"order-1"),
    );
    feed_ledger(
        &dir,
        &funding(&addr, 3 * RTM, 1),
        101,
        Hash256::of(b"order-2"),
    );
    let sw = Arc::new(Switch::default());
    rl_core::set_broadcaster(sw.clone()).unwrap();

    let d1 = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();
    let d2 = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();
    assert_ne!(
        change_of(&d1),
        change_of(&d2),
        "two drafts, two change indexes"
    );
    core.confirm(d2.id, pw())
        .await
        .unwrap_or_else(|e| panic!("confirm d2: {e}"));
    assert_eq!(internal_counter(&dir).as_deref(), Some("2"));
    core.confirm(d1.id, pw())
        .await
        .unwrap_or_else(|e| panic!("confirm d1: {e}"));
    assert_eq!(
        internal_counter(&dir).as_deref(),
        Some("2"),
        "confirming the older draft must not lower the stored counter"
    );
    release(&mut guard).await;
}

#[tokio::test]
async fn crash_after_the_row_write_keeps_the_change_watched() {
    let (mut guard, dir, _words) = start_wallet("crash").await;
    let core = guard.as_ref().unwrap();
    core.unlock(pw()).await.unwrap();
    let addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &funding(&addr, 2 * RTM, 0),
        100,
        Hash256::of(b"crash-1"),
    );
    // The send never goes out: the state a crash between the row write and
    // the broadcast leaves on disk.
    let sw = Arc::new(Switch::default());
    sw.fail.store(true, Ordering::SeqCst);
    rl_core::set_broadcaster(sw.clone()).unwrap();
    let d = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();
    let change = change_of(&d);
    assert!(core.confirm(d.id, pw()).await.is_err());
    release(&mut guard).await;

    // Restart on the same data dir.
    *guard = Some(Core::start(cfg(&dir)).unwrap_or_else(|e| panic!("restart: {e}")));
    assert_eq!(
        internal_row(&dir, 0).as_ref(),
        Some(&change),
        "the change row survives the restart"
    );
    let watch = RuntimeWatch.watch().expect("watch set");
    assert!(
        watch.hash160s.contains(&p2pkh_hash160(&change)),
        "the change address is watched after the restart"
    );
    let paid = funding(&change, RTM / 3, 7);
    feed_ledger(&dir, &paid, 101, Hash256::of(b"crash-2"));
    let ledger = Ledger::open(ledger_path(&dir), Params::REGTEST).expect("ledger");
    assert!(
        ledger
            .utxos()
            .expect("utxos")
            .iter()
            .any(|v| v.txid == paid.txid()),
        "a coin paid to the change address is recorded"
    );
    release(&mut guard).await;
}

#[tokio::test]
async fn two_confirms_sharing_a_coin_sign_once() {
    let (mut guard, dir, _words) = start_wallet("share").await;
    let core = guard.as_ref().unwrap();
    core.unlock(pw()).await.unwrap();
    let addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &funding(&addr, 2 * RTM, 0),
        100,
        Hash256::of(b"share-1"),
    );
    let gate = Arc::new(Gate::default());
    rl_core::set_broadcaster(gate.clone()).unwrap();

    // Two drafts spending the only coin.
    let d1 = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();
    let d2 = core
        .draft_send(send_req(foreign_addr(), RTM / 2))
        .await
        .unwrap();
    assert_eq!(d1.inputs, d2.inputs, "both drafts spend the same coin");

    let (r1, r2) = tokio::join!(core.confirm(d1.id, pw()), async {
        // The first confirm is signed and in flight (its broadcast waits).
        gate.in_flight().await;
        let r = core.confirm(d2.id, pw()).await;
        gate.open.notify_one();
        r
    });
    r1.unwrap_or_else(|e| panic!("the first confirm goes out: {e}"));
    let e = r2.expect_err("the second confirm must be refused");
    assert!(
        matches!(&e, CoreError::Other(m) if m == "draft is stale: an input is held by another send"),
        "refused before signing, with the stale-draft wording: {e:?}"
    );
    assert_eq!(
        gate.calls.load(Ordering::SeqCst),
        1,
        "nothing is signed and broadcast twice"
    );
    // The refused draft is dropped, like any stale draft.
    let e2 = core.confirm(d2.id, pw()).await.unwrap_err();
    assert!(matches!(e2, CoreError::UnknownDraft), "{e2:?}");
    release(&mut guard).await;
}

#[tokio::test]
async fn a_confirm_in_flight_cannot_be_confirmed_again() {
    let (mut guard, dir, _words) = start_wallet("again").await;
    let core = guard.as_ref().unwrap();
    core.unlock(pw()).await.unwrap();
    let addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &funding(&addr, 2 * RTM, 0),
        100,
        Hash256::of(b"again-1"),
    );
    let gate = Arc::new(Gate::default());
    rl_core::set_broadcaster(gate.clone()).unwrap();
    let d = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();

    let (r1, r2) = tokio::join!(core.confirm(d.id, pw()), async {
        // The confirm is signed and in flight (its broadcast waits).
        gate.in_flight().await;
        let r = core.confirm(d.id, pw()).await;
        gate.open.notify_one();
        r
    });
    r1.unwrap_or_else(|e| panic!("the confirm goes out: {e}"));
    assert!(matches!(r2, Err(CoreError::UnknownDraft)), "{r2:?}");
    assert_eq!(
        gate.calls.load(Ordering::SeqCst),
        1,
        "the draft is signed and broadcast once"
    );
    release(&mut guard).await;
}

// ---------------------------------------------------------------------------
// P6-V06 (finding 004, the owner, 11-22): "Send again at Priority (2 sat/vB)".

/// The peer reason Core sends when a fee is under the relay floor
/// (`REJECT_INSUFFICIENTFEE`), as rl-spv reports it.
const FEE_REASON: &str = "tx: min relay fee not met";

/// A broadcaster that refuses every send with `reason` while it is set
/// (`CoreError::BroadcastRejected`, the P2P broadcaster's error for a
/// peer's reject; its `fee` flag, the wire code 0x42 since P6-X83, is set
/// for [`FEE_REASON`]) and accepts otherwise; it keeps every tx it saw.
#[derive(Default)]
struct Refuser {
    reason: Mutex<Option<String>>,
    seen: Mutex<Vec<RawTx>>,
}

impl Refuser {
    fn refuse(&self, reason: Option<&str>) {
        *self.reason.lock().unwrap() = reason.map(str::to_owned);
    }

    fn seen(&self) -> Vec<RawTx> {
        self.seen.lock().unwrap().clone()
    }
}

impl Broadcaster for Refuser {
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> Pin<Box<dyn Future<Output = Result<Txid, CoreError>> + Send + 'a>> {
        self.seen.lock().unwrap().push(tx.clone());
        let reason = self.reason.lock().unwrap().clone();
        let id = tx.txid();
        Box::pin(async move {
            match reason {
                Some(r) => Err(CoreError::BroadcastRejected {
                    fee: r == FEE_REASON,
                    reason: r,
                }),
                None => Ok(id),
            }
        })
    }
}

fn prev_outs(tx: &RawTx) -> Vec<OutPoint> {
    tx.inputs.iter().map(|i| i.prev_out).collect()
}

/// A wallet with two coins a 1 RTM send needs both of (0.6 + 0.7 RTM).
async fn two_coin_wallet(
    tag: &str,
) -> (
    tokio::sync::MutexGuard<'static, Option<Core>>,
    PathBuf,
    Arc<Refuser>,
) {
    let (guard, dir, _words) = start_wallet(tag).await;
    let core = guard.as_ref().unwrap();
    core.unlock(pw()).await.unwrap();
    let addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &funding(&addr, 60_000_000, 0),
        100,
        Hash256::of(b"v06-1"),
    );
    feed_ledger(
        &dir,
        &funding(&addr, 70_000_000, 1),
        101,
        Hash256::of(b"v06-2"),
    );
    let refuser = Arc::new(Refuser::default());
    refuser.refuse(Some(FEE_REASON));
    // The production wrapper: a refusal records no own broadcast.
    rl_core::set_broadcaster(Arc::new(rl_core::RecordingBroadcaster::new(
        refuser.clone(),
    )))
    .unwrap();
    (guard, dir, refuser)
}

#[tokio::test]
async fn a_fee_refusal_redrafts_at_priority_over_the_same_inputs() {
    let (mut guard, _dir, refuser) = two_coin_wallet("v06-redraft").await;
    let core = guard.as_ref().unwrap();

    // The default (Minimum) send: fee = size × 1, both coins.
    let d = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap_or_else(|e| panic!("draft: {e}"));
    assert_eq!(d.inputs.len(), 2, "{d:?}");
    assert_eq!(d.miner_fee_sats, u64::from(d.size_bytes), "{d:?}");
    let e = core.confirm(d.id, pw()).await.unwrap_err();
    assert!(
        matches!(&e, CoreError::BroadcastRejected { reason: r, fee: true } if r == FEE_REASON),
        "{e:?}"
    );
    let refused = refuser.seen()[0].clone();

    // The re-draft: a NEW draft for review — nothing is sent by it.
    let r = core
        .redraft_at_priority(d.id)
        .await
        .unwrap_or_else(|e| panic!("redraft_at_priority: {e}"));
    assert_ne!(r.id, d.id);
    assert_eq!(refuser.seen().len(), 1, "the re-draft sends nothing");
    // Same recipient, same amount; only the fee and the change move.
    assert_eq!(r.outputs[0].address, d.outputs[0].address);
    assert_eq!(r.outputs[0].value_sats, Some(RTM));
    assert_eq!(r.inputs, d.inputs, "the same coins, in the same order");
    assert_eq!(r.size_bytes, d.size_bytes);
    assert_eq!(r.miner_fee_sats, 2 * u64::from(r.size_bytes), "{r:?}");
    let change = |x: &rl_core::api::Draft| x.outputs[x.change_index.unwrap()].value_sats.unwrap();
    assert_eq!(change(&d) - change(&r), u64::from(d.size_bytes));
    // Single use.
    assert!(matches!(
        core.redraft_at_priority(d.id).await,
        Err(CoreError::UnknownDraft)
    ));

    // Reviewed and confirmed like any draft: the signed tx spends EXACTLY
    // the refused transaction's inputs, in order, and pays the same output.
    refuser.refuse(None);
    core.confirm(r.id, pw())
        .await
        .unwrap_or_else(|e| panic!("confirm the re-draft: {e}"));
    let sent = refuser.seen()[1].clone();
    assert_eq!(prev_outs(&sent), prev_outs(&refused));
    assert_eq!(sent.outputs[0].value, refused.outputs[0].value);
    assert_eq!(sent.outputs[0].script, refused.outputs[0].script);
    release(&mut guard).await;
}

#[tokio::test]
async fn no_priority_redraft_without_the_same_inputs() {
    let (mut guard, _dir, refuser) = two_coin_wallet("v06-none").await;
    let core = guard.as_ref().unwrap();

    // A refusal that is not about the fee: no re-draft.
    refuser.refuse(Some("tx: bad-txns-inputs-missingorspent"));
    let d = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();
    core.confirm(d.id, pw()).await.unwrap_err();
    assert!(matches!(
        core.redraft_at_priority(d.id).await,
        Err(CoreError::UnknownDraft)
    ));

    // Max keeps no "same amount" to repeat: no re-draft.
    refuser.refuse(Some(FEE_REASON));
    let max = core
        .draft_send(SendRequest {
            amount: SendAmount::Max,
            ..send_req(foreign_addr(), 0)
        })
        .await
        .unwrap();
    core.confirm(max.id, pw()).await.unwrap_err();
    assert!(matches!(
        core.redraft_at_priority(max.id).await,
        Err(CoreError::UnknownDraft)
    ));

    // A send already at Priority: nothing higher to offer.
    let p = core
        .draft_send(SendRequest {
            fee_rate_sats_per_vb: Some(2),
            ..send_req(foreign_addr(), RTM)
        })
        .await
        .unwrap();
    core.confirm(p.id, pw()).await.unwrap_err();
    assert!(core.redraft_at_priority(p.id).await.is_err());

    // V33's hold: another send in flight holds one of the inputs — no
    // re-draft, and the hold stays.
    let d = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();
    core.confirm(d.id, pw()).await.unwrap_err();
    let other = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();
    assert_eq!(other.inputs, d.inputs);
    let gate = Arc::new(Gate::default());
    rl_core::set_broadcaster(gate.clone()).unwrap();
    let (sent, held) = tokio::join!(core.confirm(other.id, pw()), async {
        gate.in_flight().await;
        let r = core.redraft_at_priority(d.id).await;
        gate.open.notify_one();
        r
    });
    sent.unwrap_or_else(|e| panic!("the other send goes out: {e}"));
    let e = held.expect_err("a held input refuses the re-draft");
    assert!(
        matches!(&e, CoreError::Other(m) if m.contains("no longer all available")),
        "{e:?}"
    );

    release(&mut guard).await;
}

#[tokio::test]
async fn no_priority_redraft_when_an_input_is_spent() {
    // The coins are gone (a refused send's input spent elsewhere): no
    // re-draft, never a substitute coin.
    let (mut guard, dir2, refuser) = two_coin_wallet("v06-gone").await;
    let core = guard.as_ref().unwrap();
    let d = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();
    core.confirm(d.id, pw()).await.unwrap_err();
    let refused = refuser.seen()[0].clone();
    let spend = RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: refused.inputs[0].prev_out,
            script_sig: vec![],
            sequence: 0xFFFF_FFFF,
        }],
        outputs: vec![TxOut {
            value: 1_000,
            script: p2pkh_script(&foreign_addr()),
        }],
        nlocktime: 0,
        extra_payload: vec![],
    };
    feed_ledger(&dir2, &spend, 102, Hash256::of(b"v06-3"));
    let e = core
        .redraft_at_priority(d.id)
        .await
        .expect_err("a spent input refuses the re-draft");
    assert!(
        matches!(&e, CoreError::Other(m) if m.contains("no longer all available")),
        "{e:?}"
    );
    release(&mut guard).await;
}

#[tokio::test]
async fn the_priority_redraft_never_takes_a_better_coin() {
    // P6-V06-R: a coin that arrives after the refusal — one the free
    // selection prefers — never enters the re-draft, so the re-draft and
    // the refused transaction always conflict.
    let (mut guard, dir, refuser) = two_coin_wallet("v06-third").await;
    let core = guard.as_ref().unwrap();
    let d = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();
    core.confirm(d.id, pw()).await.unwrap_err();
    let refused = refuser.seen()[0].clone();
    let addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &funding(&addr, 5 * RTM, 2),
        102,
        Hash256::of(b"v06-4"),
    );
    let free = core
        .draft_send(SendRequest {
            fee_rate_sats_per_vb: Some(2),
            ..send_req(foreign_addr(), RTM)
        })
        .await
        .unwrap();
    assert_ne!(free.inputs, d.inputs, "a free selection picks other coins");
    let r = core
        .redraft_at_priority(d.id)
        .await
        .unwrap_or_else(|e| panic!("redraft_at_priority: {e}"));
    assert_eq!(r.inputs, d.inputs, "the refused coins only, in order");
    assert_eq!(r.outputs[0].value_sats, Some(RTM));
    assert_eq!(r.miner_fee_sats, 2 * u64::from(r.size_bytes), "{r:?}");
    refuser.refuse(None);
    core.confirm(r.id, pw())
        .await
        .unwrap_or_else(|e| panic!("confirm the re-draft: {e}"));
    assert_eq!(prev_outs(&refuser.seen()[1]), prev_outs(&refused));
    release(&mut guard).await;
}

#[tokio::test]
async fn a_lock_forgets_the_refused_send() {
    // P6-V06-R: the remembered refusal is cleared on lock, like the drafts.
    let (mut guard, _dir, _refuser) = two_coin_wallet("v06-lock").await;
    let core = guard.as_ref().unwrap();
    let d = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();
    core.confirm(d.id, pw()).await.unwrap_err();
    core.lock().await;
    core.unlock(pw()).await.unwrap();
    assert!(matches!(
        core.redraft_at_priority(d.id).await,
        Err(CoreError::UnknownDraft)
    ));
    release(&mut guard).await;
}

// ---------------------------------------------------------------------------
// P6-X01 (closing-review findings 103, 104; the owner, 11-24 "Fix in v1"): an
// own send is recorded BEFORE its broadcast, and the hold of a send in
// flight survives a lock.

/// What the ledger on disk says about `coin` (its output 0): the txid that
/// spends it and that transaction's status, or `None` while it is unspent.
fn spend_on_disk(data_dir: &Path, coin: &RawTx) -> Option<(Txid, Option<TxStatus>)> {
    let ledger = Ledger::open(ledger_path(data_dir), Params::REGTEST).expect("ledger open");
    let row = ledger
        .utxos()
        .expect("utxos")
        .into_iter()
        .find(|v| v.txid == coin.txid() && v.vout == 0)
        .expect("the funding coin's row");
    row.spent_by
        .map(|(by, _)| (by, ledger.status_of(&by).expect("status_of")))
}

/// Finding 103, test 1: while the broadcast is still pending, the ledger on
/// disk already lists the transaction (Pending) and holds its input. Before
/// P6-X01 the row was written only after the broadcast returned.
#[tokio::test]
async fn p6_x01_the_send_is_on_disk_while_its_broadcast_waits() {
    let (mut guard, dir, _words) = start_wallet("x01-flight").await;
    let core = guard.as_ref().unwrap();
    core.unlock(pw()).await.unwrap();
    let addr = core.receive_address(None).await;
    let coin = funding(&addr, 2 * RTM, 0);
    feed_ledger(&dir, &coin, 100, Hash256::of(b"x01-flight-1"));
    let gate = Arc::new(Gate::default());
    rl_core::set_broadcaster(Arc::new(rl_core::RecordingBroadcaster::new(gate.clone()))).unwrap();
    let d = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();

    let (sent, in_flight) = tokio::join!(core.confirm(d.id, pw()), async {
        gate.in_flight().await;
        let seen = spend_on_disk(&dir, &coin);
        gate.open.notify_one();
        seen
    });
    let txid = sent.unwrap_or_else(|e| panic!("the confirm goes out: {e}"));
    assert_eq!(
        in_flight,
        Some((txid, Some(TxStatus::Pending))),
        "the send is a ledger fact, and its coin is held, before the broadcast returns"
    );
    assert_eq!(
        spend_on_disk(&dir, &coin),
        Some((txid, Some(TxStatus::Pending))),
        "and it stays one after an accepted broadcast"
    );
    release(&mut guard).await;
}

/// Finding 103, the crash-in-the-window test: the app dies between the
/// record and the end of the broadcast (the confirm future is dropped while
/// the broadcaster waits — nothing after the broadcast ever runs). After a
/// restart on the same data dir the payment is in the history, its input is
/// still held, and the next send cannot spend that coin again. Before
/// P6-X01 the restarted wallet had no row and offered the coin again.
#[tokio::test]
async fn p6_x01_a_kill_during_the_broadcast_keeps_the_payment() {
    let (mut guard, dir, _words) = start_wallet("x01-kill").await;
    let core = guard.as_ref().unwrap();
    core.unlock(pw()).await.unwrap();
    let addr = core.receive_address(None).await;
    let coin = funding(&addr, 2 * RTM, 0);
    feed_ledger(&dir, &coin, 100, Hash256::of(b"x01-kill-1"));
    let gate = Arc::new(Gate::default());
    rl_core::set_broadcaster(Arc::new(rl_core::RecordingBroadcaster::new(gate.clone()))).unwrap();
    let d = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();

    // The kill: the confirm is dropped while its broadcast is in flight.
    tokio::select! {
        r = core.confirm(d.id, pw()) => panic!("the gated confirm returned: {r:?}"),
        () = gate.in_flight() => {}
    }
    let (txid, status) = spend_on_disk(&dir, &coin).expect("recorded before the broadcast");
    assert_eq!(status, Some(TxStatus::Pending));
    release(&mut guard).await;

    // Restart on the same data dir.
    *guard = Some(Core::start(cfg(&dir)).unwrap_or_else(|e| panic!("restart: {e}")));
    let core = guard.as_ref().unwrap();
    assert_eq!(
        spend_on_disk(&dir, &coin),
        Some((txid, Some(TxStatus::Pending))),
        "the payment and its hold survive the restart"
    );
    core.unlock(pw()).await.unwrap();
    let history = core.history(HistoryQuery::default()).await;
    assert!(
        history.iter().any(|t| t.txid == txid),
        "the payment is in the history after the restart: {history:?}"
    );
    // The only coin is held: a second payment of the same amount cannot be
    // built from it (the unconfirmed change is smaller than the amount).
    let e = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .expect_err("the held coin must not be offered again");
    assert!(matches!(e, CoreError::InsufficientFunds { .. }), "{e:?}");
    release(&mut guard).await;
}

/// Finding 103, "must not change": a send the network did not take leaves
/// no row and its coin spendable — the record written before the broadcast
/// is undone. The same wallet then sends normally.
#[tokio::test]
async fn p6_x01_a_send_the_network_did_not_take_leaves_no_row() {
    let (mut guard, dir, _words) = start_wallet("x01-undo").await;
    let core = guard.as_ref().unwrap();
    core.unlock(pw()).await.unwrap();
    let addr = core.receive_address(None).await;
    let coin = funding(&addr, 2 * RTM, 0);
    feed_ledger(&dir, &coin, 100, Hash256::of(b"x01-undo-1"));
    let sw = Arc::new(Switch::default());
    sw.fail.store(true, Ordering::SeqCst);
    rl_core::set_broadcaster(Arc::new(rl_core::RecordingBroadcaster::new(sw.clone()))).unwrap();

    let d = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();
    core.confirm(d.id, pw()).await.unwrap_err();
    let refused = sw.last.lock().unwrap().clone().expect("the signed tx");
    assert_eq!(spend_on_disk(&dir, &coin), None, "the coin is free again");
    {
        let ledger = Ledger::open(ledger_path(&dir), Params::REGTEST).expect("ledger");
        assert_eq!(
            ledger.status_of(&refused.txid()).expect("status_of"),
            None,
            "a send that never went out leaves no row"
        );
        assert!(
            ledger
                .utxos()
                .expect("utxos")
                .iter()
                .all(|v| v.txid != refused.txid()),
            "and no change coin"
        );
    }

    sw.fail.store(false, Ordering::SeqCst);
    let d = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap_or_else(|e| panic!("the coin is spendable again: {e}"));
    let txid = core.confirm(d.id, pw()).await.unwrap();
    assert_eq!(
        spend_on_disk(&dir, &coin),
        Some((txid, Some(TxStatus::Pending)))
    );
    release(&mut guard).await;
}

/// Finding 104: a lock while a send is being broadcast keeps that send's
/// hold. After the unlock, a new draft over the same coin is refused at
/// confirm ("held by another send") and nothing is signed twice. The raw
/// gate (no recorder) leaves the in-flight entry as the only hold, which is
/// the hold this finding is about. Before: the lock dropped it and the
/// second confirm was signed and sent.
#[tokio::test]
async fn p6_x01_a_lock_keeps_the_hold_of_a_send_in_flight() {
    let (mut guard, dir, _words) = start_wallet("x01-lock").await;
    let core = guard.as_ref().unwrap();
    core.unlock(pw()).await.unwrap();
    let addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &funding(&addr, 2 * RTM, 0),
        100,
        Hash256::of(b"x01-lock-1"),
    );
    let gate = Arc::new(Gate::default());
    rl_core::set_broadcaster(gate.clone()).unwrap();
    let d1 = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();
    // A draft still awaiting confirmation: the lock drops it, as before.
    let waiting = core
        .draft_send(send_req(foreign_addr(), RTM / 4))
        .await
        .unwrap();

    let (r1, r2) = tokio::join!(core.confirm(d1.id, pw()), async {
        gate.in_flight().await;
        core.lock().await;
        core.unlock(pw()).await.unwrap();
        let gone = core.confirm(waiting.id, pw()).await;
        assert!(
            matches!(gone, Err(CoreError::UnknownDraft)),
            "a draft awaiting confirmation is dropped by the lock: {gone:?}"
        );
        let d2 = core
            .draft_send(send_req(foreign_addr(), RTM / 2))
            .await
            .unwrap();
        assert_eq!(d1.inputs, d2.inputs, "both drafts spend the same coin");
        let r = core.confirm(d2.id, pw()).await;
        gate.open.notify_one();
        r
    });
    r1.unwrap_or_else(|e| panic!("the first confirm goes out: {e}"));
    let e = r2.expect_err("the second confirm must be refused");
    assert!(
        matches!(&e, CoreError::Other(m) if m == "draft is stale: an input is held by another send"),
        "refused before signing: {e:?}"
    );
    assert_eq!(
        gate.calls.load(Ordering::SeqCst),
        1,
        "nothing is signed and broadcast twice"
    );
    release(&mut guard).await;
}

/// A broadcaster whose call waits like [`Gate`] and is then refused for its
/// fee.
#[derive(Default)]
struct GatedRefuser {
    entered: tokio::sync::Notify,
    open: tokio::sync::Notify,
}

impl Broadcaster for GatedRefuser {
    fn broadcast<'a>(
        &'a self,
        _tx: &'a RawTx,
    ) -> Pin<Box<dyn Future<Output = Result<Txid, CoreError>> + Send + 'a>> {
        Box::pin(async move {
            self.entered.notify_one();
            self.open.notified().await;
            Err(CoreError::BroadcastRejected {
                reason: FEE_REASON.into(),
                fee: true,
            })
        })
    }
}

/// P6-V06-R holds with finding 104's kept entry: a fee refusal that arrives
/// after a lock offers no "Send again at Priority" (nothing is ever built
/// from before a lock).
#[tokio::test]
async fn p6_x01_a_fee_refusal_after_a_lock_offers_nothing() {
    let (mut guard, dir, _words) = start_wallet("x01-lock-fee").await;
    let core = guard.as_ref().unwrap();
    core.unlock(pw()).await.unwrap();
    let addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &funding(&addr, 2 * RTM, 0),
        100,
        Hash256::of(b"x01-lock-fee-1"),
    );
    let refuser = Arc::new(GatedRefuser::default());
    rl_core::set_broadcaster(refuser.clone()).unwrap();
    let d = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();
    let (r, ()) = tokio::join!(core.confirm(d.id, pw()), async {
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            refuser.entered.notified(),
        )
        .await
        .expect("the confirm never reached the broadcaster");
        core.lock().await;
        core.unlock(pw()).await.unwrap();
        refuser.open.notify_one();
    });
    assert!(
        matches!(r, Err(CoreError::BroadcastRejected { .. })),
        "{r:?}"
    );
    assert!(matches!(
        core.redraft_at_priority(d.id).await,
        Err(CoreError::UnknownDraft)
    ));
    release(&mut guard).await;
}

// ---------------------------------------------------------------------------
// P6-X78 (option C, the owner, 11-25; wave4-ASSIGN finding 110 Q1): for 48 h
// after a send the network refused (`BroadcastRejected`: undone, its coins
// freed), every new send spends at least one coin of it, so a retry can only
// conflict with it — and the review sheet says only one of the two can go
// through.

/// A peer reject that is not about the fee.
const BAD_REASON: &str = "tx: bad-txns-in-belowout";

/// The draft warning a send that spends a refused send's coin carries.
const SPENDS_REFUSED: &str = "This send spends a coin of a send the network refused, so only one of the two can ever go through";

/// The settings row the refused sends are kept in: one line per send, its
/// unix seconds, then its coins.
const REFUSED_KEY: &str = "send.refused_recent";

/// The coins a 1 RTM send needs both of (0.6 + 0.7 RTM), a 1 RTM send over
/// them that two peers refuse, then a 5 RTM coin the free selection takes
/// alone. The refuser accepts from here on.
async fn refused_then_richer(
    tag: &str,
) -> (
    tokio::sync::MutexGuard<'static, Option<Core>>,
    PathBuf,
    Arc<Refuser>,
    RawTx,
) {
    let (guard, dir, refuser) = two_coin_wallet(tag).await;
    refuser.refuse(Some(BAD_REASON));
    let core = guard.as_ref().unwrap();
    let d = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();
    assert_eq!(d.inputs.len(), 2, "{d:?}");
    let e = core.confirm(d.id, pw()).await.unwrap_err();
    assert!(matches!(&e, CoreError::BroadcastRejected { .. }), "{e:?}");
    let refused = refuser.seen()[0].clone();
    let addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &funding(&addr, 5 * RTM, 2),
        102,
        Hash256::of(b"x78-richer"),
    );
    refuser.refuse(None);
    (guard, dir, refuser, refused)
}

/// The input values of a draft (the refused coins are 0.6 and 0.7 RTM, the
/// later one 5 RTM).
fn input_values(d: &rl_core::api::Draft) -> Vec<u64> {
    d.inputs.iter().filter_map(|i| i.value_sats).collect()
}

fn spends_a_refused_value(d: &rl_core::api::Draft) -> bool {
    input_values(d)
        .iter()
        .any(|v| *v == 60_000_000 || *v == 70_000_000)
}

fn rewrite_refused_row(dir: &Path, f: impl Fn(&str) -> String) {
    let db = rl_store::WalletDb::open(ledger_path(dir)).expect("open db");
    let row = db
        .settings_get(REFUSED_KEY)
        .expect("settings_get")
        .expect("the refused send is remembered on disk");
    db.settings_set(REFUSED_KEY, &f(&row))
        .expect("settings_set");
}

#[tokio::test]
async fn x78_a_retry_after_a_refusal_spends_a_refused_coin() {
    let (mut guard, _dir, refuser, refused) = refused_then_richer("x78-retry").await;
    let core = guard.as_ref().unwrap();
    let d = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap_or_else(|e| panic!("draft: {e}"));
    assert!(spends_a_refused_value(&d), "{d:?}");
    assert!(
        d.warnings.iter().any(|w| w == SPENDS_REFUSED),
        "the review sheet says only one can go through: {d:?}"
    );
    core.confirm(d.id, pw())
        .await
        .unwrap_or_else(|e| panic!("confirm: {e}"));
    let sent = refuser.seen().last().unwrap().clone();
    assert!(
        prev_outs(&sent)
            .iter()
            .any(|o| prev_outs(&refused).contains(o)),
        "the signed retry conflicts with the refused send"
    );
    release(&mut guard).await;
}

#[tokio::test]
async fn x78_every_send_kind_spends_a_refused_coin() {
    let (mut guard, _dir, _refuser, _refused) = refused_then_richer("x78-kinds").await;
    let core = guard.as_ref().unwrap();
    // Fee included: the free pick is the 5 RTM coin alone.
    let fi = core
        .draft_send(SendRequest {
            amount: SendAmount::FeeIncluded(RTM),
            ..send_req(foreign_addr(), 0)
        })
        .await
        .unwrap_or_else(|e| panic!("fee-included draft: {e}"));
    assert!(spends_a_refused_value(&fi), "{fi:?}");
    assert!(fi.warnings.iter().any(|w| w == SPENDS_REFUSED), "{fi:?}");
    // Priority rate.
    let p = core
        .draft_send(SendRequest {
            fee_rate_sats_per_vb: Some(2),
            ..send_req(foreign_addr(), RTM / 2)
        })
        .await
        .unwrap_or_else(|e| panic!("priority draft: {e}"));
    assert!(spends_a_refused_value(&p), "{p:?}");
    // Send all spends every coin, the refused ones too.
    let max = core
        .draft_send(SendRequest {
            amount: SendAmount::Max,
            ..send_req(foreign_addr(), 0)
        })
        .await
        .unwrap_or_else(|e| panic!("max draft: {e}"));
    assert_eq!(input_values(&max).len(), 3, "{max:?}");
    assert!(max.warnings.iter().any(|w| w == SPENDS_REFUSED), "{max:?}");
    release(&mut guard).await;
}

#[tokio::test]
async fn x78_the_rule_holds_after_a_restart() {
    let (mut guard, dir, _refuser, _refused) = refused_then_richer("x78-restart").await;
    release(&mut guard).await;
    *guard = Some(Core::start(cfg(&dir)).unwrap_or_else(|e| panic!("restart: {e}")));
    let core = guard.as_ref().unwrap();
    core.unlock(pw()).await.unwrap();
    let d = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap_or_else(|e| panic!("draft after the restart: {e}"));
    assert!(spends_a_refused_value(&d), "{d:?}");
    release(&mut guard).await;
}

#[tokio::test]
async fn x78_the_rule_ends_after_48_hours() {
    let (mut guard, dir, _refuser, _refused) = refused_then_richer("x78-expiry").await;
    // Move the refusal 48 h and a minute into the past.
    rewrite_refused_row(&dir, |row| {
        row.lines()
            .map(|l| {
                let (at, coins) = l.split_once(' ').expect("unix seconds, then the coins");
                let at: i64 = at.parse().expect("unix seconds");
                format!("{} {coins}", at - 48 * 3600 - 60)
            })
            .collect::<Vec<_>>()
            .join("\n")
    });
    let core = guard.as_ref().unwrap();
    let d = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();
    assert_eq!(
        input_values(&d),
        vec![5 * RTM],
        "the free pick again: {d:?}"
    );
    assert!(!d.warnings.iter().any(|w| w == SPENDS_REFUSED), "{d:?}");
    release(&mut guard).await;
}

#[tokio::test]
async fn x78_two_refused_sends_need_a_coin_of_each() {
    let (mut guard, dir, _refuser, refused) = refused_then_richer("x78-two").await;
    // Split the one refused send into two, one coin each.
    let ins = prev_outs(&refused);
    rewrite_refused_row(&dir, |row| {
        let at = row.split_once(' ').expect("unix seconds").0.to_owned();
        ins.iter()
            .map(|o| format!("{at} {}:{}", o.txid, o.vout))
            .collect::<Vec<_>>()
            .join("\n")
    });
    let core = guard.as_ref().unwrap();
    let d = core
        .draft_send(send_req(foreign_addr(), RTM / 2))
        .await
        .unwrap();
    let mut values = input_values(&d);
    values.sort_unstable();
    assert_eq!(values, vec![60_000_000, 70_000_000], "{d:?}");
    release(&mut guard).await;
}

#[tokio::test]
async fn x78_a_draft_made_before_the_refusal_cannot_confirm_after_it() {
    let (mut guard, dir, refuser) = two_coin_wallet("x78-stale").await;
    let core = guard.as_ref().unwrap();
    let d1 = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();
    let addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &funding(&addr, 5 * RTM, 2),
        102,
        Hash256::of(b"x78-stale"),
    );
    let d2 = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();
    assert_eq!(input_values(&d2), vec![5 * RTM], "{d2:?}");
    refuser.refuse(Some(BAD_REASON));
    assert!(matches!(
        core.confirm(d1.id, pw()).await,
        Err(CoreError::BroadcastRejected { .. })
    ));
    refuser.refuse(None);
    let e = core
        .confirm(d2.id, pw())
        .await
        .expect_err("a draft without a refused coin is stale after the refusal");
    assert!(
        matches!(&e, CoreError::Other(m) if m.contains("draft is stale")),
        "{e:?}"
    );
    assert_eq!(refuser.seen().len(), 1, "nothing more went out");
    let d3 = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();
    assert!(spends_a_refused_value(&d3), "{d3:?}");
    core.confirm(d3.id, pw())
        .await
        .unwrap_or_else(|e| panic!("the new draft goes out: {e}"));
    release(&mut guard).await;
}

#[tokio::test]
async fn x78_normal_sends_are_unchanged() {
    // No refusal, a send that never reached a peer, and an accepted send:
    // none of them adds the rule.
    let (mut guard, dir, refuser) = two_coin_wallet("x78-normal").await;
    let core = guard.as_ref().unwrap();
    let addr = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &funding(&addr, 5 * RTM, 2),
        102,
        Hash256::of(b"x78-normal"),
    );
    let d = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();
    assert_eq!(input_values(&d), vec![5 * RTM], "{d:?}");
    assert!(d.warnings.is_empty(), "{d:?}");
    // Never written to a peer (`Other`, not `BroadcastRejected`).
    let sw = Arc::new(Switch::default());
    sw.fail.store(true, Ordering::SeqCst);
    rl_core::set_broadcaster(Arc::new(rl_core::RecordingBroadcaster::new(sw.clone()))).unwrap();
    assert!(core.confirm(d.id, pw()).await.is_err());
    let d = core
        .draft_send(send_req(foreign_addr(), RTM))
        .await
        .unwrap();
    assert_eq!(input_values(&d), vec![5 * RTM], "{d:?}");
    assert!(d.warnings.is_empty(), "{d:?}");
    // Accepted.
    refuser.refuse(None);
    rl_core::set_broadcaster(Arc::new(rl_core::RecordingBroadcaster::new(
        refuser.clone(),
    )))
    .unwrap();
    core.confirm(d.id, pw()).await.unwrap();
    let d = core
        .draft_send(send_req(foreign_addr(), RTM / 2))
        .await
        .unwrap();
    assert!(!d.warnings.iter().any(|w| w == SPENDS_REFUSED), "{d:?}");
    let db = rl_store::WalletDb::open(ledger_path(&dir)).expect("open db");
    assert_eq!(db.settings_get(REFUSED_KEY).expect("settings_get"), None);
    release(&mut guard).await;
}
