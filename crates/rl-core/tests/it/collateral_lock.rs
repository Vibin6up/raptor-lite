//! P6-X88: the smartnode collateral lock through the real `Core` API on a
//! node-less regtest Core (spec `SMARTNODE-CORE-SPEC.md` F5, T1-1).
//!
//! The wallet's coins are fed straight into its ledger (the `send_golden`
//! pattern), so the coin of exactly the collateral amount is mined and
//! confirmed. On regtest the lock's collateral amount is 1,800 RTM (see
//! `rl_wallet::smartnode::lock`: Core's own regtest 10 RTM is the funding
//! amount of many live tests).
//!
//! Covered: Send max leaves the locked coin and says so in one line; a send
//! that only the locked coin could pay is the typed
//! `CoreError::CollateralLocked`; one satoshi off is a normal coin; the
//! Tools list's `collateral_coins`; unlock, and the coin spends; the choice
//! survives a restart; a coin locked after its draft is never signed; an
//! unreadable lock state locks every collateral; consolidation leaves it.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};

use rl_core::api::{
    CollateralCoin, Core, CoreConfig, CoreError, Draft, RestoreSource, RestoreWallet, SecretString,
    SendAmount, SendRequest,
};
use rl_core::broadcast::Broadcaster;
use rl_core::{Address, Chain, Params};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_wallet::ledger::{Ledger, LedgerEvent};

const RTM: u64 = 100_000_000;
/// The regtest collateral amount of the lock.
const COLLATERAL: u64 = 1_800 * RTM;
const PW: &str = "Collateral-Test-1!";
const WORDS: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
/// The `smartnode.collateral_unlocked` wallet setting.
const UNLOCKED_KEY: &str = "smartnode.collateral_unlocked";

static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

fn wallet_path(dir: &Path) -> PathBuf {
    dir.join("regtest").join("wallets").join("w.sqlite")
}

/// P6-X77-f1: clear the saved first-scan-pending flag (`"0"` = the
/// settled marker) — the restore entry points write `"1"`, and this
/// fixture stands for a settled wallet (it funds synthetically, never
/// runs the first scan). Must match `FIRST_SCAN_PENDING_KEY` in
/// `crates/rl-core/src/send.rs` (the module is private, so the literal
/// travels with each test file).
fn settle_first_scan(dir: &Path) {
    let db =
        rl_store::WalletDb::open(wallet_path(dir)).unwrap_or_else(|e| panic!("open ledger: {e}"));
    db.settings_set("first_scan_pending", "0")
        .unwrap_or_else(|e| panic!("settings_set: {e}"));
}

#[derive(Default)]
struct Capture(Mutex<Vec<RawTx>>);

impl Broadcaster for Capture {
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> Pin<Box<dyn Future<Output = Result<Txid, CoreError>> + Send + 'a>> {
        self.0.lock().unwrap().push(tx.clone());
        let id = tx.txid();
        Box::pin(async move { Ok(id) })
    }
}

/// P6-X88c C1 test support: a broadcaster whose single broadcast blocks until
/// the test releases it. The consolidation run holds its transaction in
/// flight — its coins reserved by the run — for as long as the gate is
/// closed, so a lock attempt lands in the send window deterministically.
#[derive(Default)]
struct HoldBroadcaster {
    rx: Mutex<Option<tokio::sync::oneshot::Receiver<Result<Txid, CoreError>>>>,
}

impl HoldBroadcaster {
    fn new() -> (Self, tokio::sync::oneshot::Sender<Result<Txid, CoreError>>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        (
            Self {
                rx: Mutex::new(Some(rx)),
            },
            tx,
        )
    }
}

impl Broadcaster for HoldBroadcaster {
    fn broadcast<'a>(
        &'a self,
        _tx: &'a RawTx,
    ) -> Pin<Box<dyn Future<Output = Result<Txid, CoreError>> + Send + 'a>> {
        let me = &self.rx;
        Box::pin(async move {
            let rx = me.lock().unwrap().take().expect("one broadcast");
            rx.await.expect("the test releases the gate")
        })
    }
}

fn p2pkh_script(addr: &Address) -> Vec<u8> {
    let h = match addr {
        Address::P2pkh(h) => *h,
        other => panic!("P2PKH-only fixture: {other:?}"),
    };
    let mut s = vec![0x76u8, 0xa9, 0x14];
    s.extend_from_slice(h.as_bytes());
    s.extend_from_slice(&[0x88, 0xac]);
    s
}

/// An address no wallet here owns.
fn foreign() -> Address {
    Address::p2pkh(Hash160::of(&[0xAB_u8; 20]))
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

fn send(amount: SendAmount) -> SendRequest {
    SendRequest {
        to: foreign(),
        amount,
        label: None,
        fee_rate_sats_per_vb: None,
        future: None,
    }
}

fn spends(draft: &Draft, value: u64) -> bool {
    draft.inputs.iter().any(|i| i.value_sats == Some(value))
}

struct Fx {
    core: Option<Core>,
    dir: PathBuf,
    seq: u32,
    _guard: tokio::sync::MutexGuard<'static, ()>,
}

impl Drop for Fx {
    /// A case that panics must not leave its runtime in the process slot.
    fn drop(&mut self) {
        if let Some(core) = self.core.take() {
            let _ = std::thread::spawn(move || {
                if let Ok(rt) = tokio::runtime::Builder::new_current_thread().build() {
                    rt.block_on(core.shutdown());
                }
            })
            .join();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Fx {
    /// An unlocked wallet from the BIP39 test vector.
    async fn hd(case: &str) -> Fx {
        let guard = LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rl-x88-collateral-{case}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let core = Core::start(cfg(&dir)).unwrap_or_else(|e| panic!("Core::start: {e}"));
        core.restore_wallet(RestoreWallet {
            name: "w".into(),
            password: SecretString::new(PW.to_string()),
            source: RestoreSource::Mnemonic {
                words: WORDS.to_string(),
                passphrase: None,
            },
            birthday: None,
        })
        .await
        .unwrap_or_else(|e| panic!("restore_wallet: {e}"));
        // P6-X77-f1: the fixture stands for a SETTLED wallet — the tests
        // fund it synthetically and never run its first scan, so clear
        // the flag the restore wrote.
        settle_first_scan(&dir);
        core.unlock(SecretString::new(PW.to_string()))
            .await
            .unwrap_or_else(|e| panic!("unlock: {e}"));
        Fx {
            core: Some(core),
            dir,
            seq: 0,
            _guard: guard,
        }
    }

    fn core(&self) -> &Core {
        self.core.as_ref().expect("core is running")
    }

    /// Shut the Core down and start a new one on the same data dir (it
    /// opens the one wallet there), unlocked.
    async fn restart(&mut self) {
        if let Some(core) = self.core.take() {
            core.shutdown().await;
        }
        let core = Core::start(cfg(&self.dir)).unwrap_or_else(|e| panic!("Core::start: {e}"));
        core.unlock(SecretString::new(PW.to_string()))
            .await
            .unwrap_or_else(|e| panic!("unlock after restart: {e}"));
        self.core = Some(core);
    }

    /// One mined, confirmed transaction paying a fresh wallet address one
    /// coin per amount; returns its txid.
    async fn fund(&mut self, amounts: &[u64]) -> Txid {
        let addr = self.core().receive_address(None).await;
        let script = p2pkh_script(&addr);
        self.seq += 1;
        let tx = RawTx {
            version: 1,
            tx_type: 0,
            inputs: vec![TxIn {
                prev_out: OutPoint {
                    txid: Hash256::ZERO,
                    vout: self.seq,
                },
                script_sig: vec![],
                sequence: 0xFFFF_FFFF,
            }],
            outputs: amounts
                .iter()
                .map(|&value| TxOut {
                    value,
                    script: script.clone(),
                })
                .collect(),
            nlocktime: 0,
            extra_payload: vec![],
        };
        let height = 100 + u64::from(self.seq);
        let mut ledger = Ledger::open(wallet_path(&self.dir), Params::REGTEST).unwrap();
        ledger
            .apply(&LedgerEvent::Mined {
                tx: tx.clone(),
                height,
                block_hash: Hash256::of(format!("x88-block-{}", self.seq).as_bytes()),
            })
            .unwrap();
        ledger
            .apply(&LedgerEvent::Tip {
                height,
                pow_verified_through: height,
                chainlocked_height: None,
            })
            .unwrap();
        tx.txid()
    }

    /// Store a raw value for the lock state, behind the Core's back.
    fn write_state(&self, value: &str) {
        let conn = rusqlite::Connection::open(wallet_path(&self.dir)).unwrap();
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![UNLOCKED_KEY, value],
        )
        .unwrap();
    }

    async fn draft(&self, amount: SendAmount) -> Result<Draft, CoreError> {
        self.core().draft_send(send(amount)).await
    }

    async fn coins(&self) -> Vec<CollateralCoin> {
        self.core().collateral_coins().await.unwrap()
    }

    async fn set_locked(&self, outpoint: OutPoint, locked: bool) {
        self.core()
            .set_collateral_locked(outpoint, locked)
            .await
            .unwrap_or_else(|e| panic!("set_collateral_locked({locked}): {e}"));
    }
}

fn locked_err(txid: Txid, vout: u32) -> CoreError {
    CoreError::CollateralLocked {
        outpoint: OutPoint { txid, vout },
    }
}

#[tokio::test]
async fn send_max_leaves_the_locked_collateral_and_says_so() {
    let mut fx = Fx::hd("max").await;
    fx.fund(&[COLLATERAL, 5 * RTM]).await;
    let d = fx.draft(SendAmount::Max).await.unwrap();
    assert!(
        !spends(&d, COLLATERAL),
        "Send max never takes the locked coin"
    );
    let input_sum: u64 = d.inputs.iter().filter_map(|i| i.value_sats).sum();
    assert_eq!(input_sum, 5 * RTM, "only the normal coin goes");
    assert_eq!(
        d.warnings.first().map(String::as_str),
        Some("The locked smartnode collateral (1,800 RTM) is left out and stays in the wallet."),
        "one line says the collateral stays: {:?}",
        d.warnings
    );
}

#[tokio::test]
async fn a_send_only_the_locked_collateral_could_pay_is_the_typed_refusal() {
    let mut fx = Fx::hd("needs").await;
    let t = fx.fund(&[COLLATERAL, 5 * RTM]).await;
    assert_eq!(
        fx.draft(SendAmount::Sats(100 * RTM)).await.unwrap_err(),
        locked_err(t, 0),
        "the 100 RTM send needs the locked coin"
    );
    assert_eq!(
        locked_err(t, 0).to_string(),
        "Not enough funds: this send needs the locked smartnode collateral. Unlock it in Tools only if you mean to end that smartnode."
    );
    // More than the wallet holds even with the collateral: plain "Not
    // enough funds".
    assert!(
        matches!(
            fx.draft(SendAmount::Sats(2_000 * RTM)).await.unwrap_err(),
            CoreError::InsufficientFunds { .. }
        ),
        "beyond the collateral too: the plain refusal"
    );
    // A small send goes without the collateral.
    let d = fx.draft(SendAmount::Sats(RTM)).await.unwrap();
    assert!(
        !spends(&d, COLLATERAL),
        "a normal send leaves the locked coin"
    );
    // The Tools list shows the coin, locked.
    let coins = fx.coins().await;
    assert_eq!(coins.len(), 1, "{coins:?}");
    assert_eq!(coins[0].outpoint, OutPoint { txid: t, vout: 0 });
    assert_eq!(coins[0].amount_sats, COLLATERAL);
    assert!(coins[0].locked, "locked by default");
}

#[tokio::test]
async fn one_satoshi_off_the_collateral_is_a_normal_coin() {
    let mut fx = Fx::hd("off").await;
    fx.fund(&[COLLATERAL + 1, COLLATERAL - 1]).await;
    let d = fx.draft(SendAmount::Sats(2_000 * RTM)).await.unwrap();
    assert!(spends(&d, COLLATERAL + 1) && spends(&d, COLLATERAL - 1));
    assert!(fx.coins().await.is_empty(), "no collateral in the list");
}

#[tokio::test]
async fn unlock_spends_the_coin_and_the_choice_survives_a_restart() {
    let mut fx = Fx::hd("unlock").await;
    let t = fx.fund(&[COLLATERAL, 5 * RTM]).await;
    let op = OutPoint { txid: t, vout: 0 };
    fx.set_locked(op, false).await;
    fx.restart().await;
    assert!(!fx.coins().await[0].locked, "unlocked after a restart");
    fx.set_locked(op, true).await;
    fx.restart().await;
    assert!(fx.coins().await[0].locked, "locked again after a restart");
    assert_eq!(
        fx.draft(SendAmount::Sats(100 * RTM)).await.unwrap_err(),
        locked_err(t, 0),
        "re-locked: refused"
    );
    fx.set_locked(op, false).await;
    let d = fx.draft(SendAmount::Sats(100 * RTM)).await.unwrap();
    assert!(spends(&d, COLLATERAL), "unlocked: the coin pays the send");
    let cap = Arc::new(Capture::default());
    rl_core::set_broadcaster(Arc::new(rl_core::RecordingBroadcaster::new(cap.clone()))).unwrap();
    fx.core()
        .confirm(d.id, SecretString::new(PW.to_string()))
        .await
        .unwrap_or_else(|e| panic!("confirm: {e}"));
    let txs = cap.0.lock().unwrap();
    assert_eq!(txs.len(), 1);
    assert!(
        txs[0].inputs.iter().any(|i| i.prev_out == op),
        "the signed tx spends the collateral"
    );
}

#[tokio::test]
async fn a_coin_locked_after_its_draft_is_never_signed() {
    let mut fx = Fx::hd("late").await;
    let t = fx.fund(&[COLLATERAL, 5 * RTM]).await;
    let op = OutPoint { txid: t, vout: 0 };
    fx.set_locked(op, false).await;
    let d = fx.draft(SendAmount::Sats(100 * RTM)).await.unwrap();
    assert!(spends(&d, COLLATERAL));
    fx.set_locked(op, true).await;
    let cap = Arc::new(Capture::default());
    rl_core::set_broadcaster(Arc::new(rl_core::RecordingBroadcaster::new(cap.clone()))).unwrap();
    assert_eq!(
        fx.core()
            .confirm(d.id, SecretString::new(PW.to_string()))
            .await
            .unwrap_err(),
        locked_err(t, 0)
    );
    assert!(cap.0.lock().unwrap().is_empty(), "nothing broadcast");
}

#[tokio::test]
async fn an_unreadable_lock_state_locks_every_collateral() {
    let mut fx = Fx::hd("closed").await;
    let t = fx.fund(&[COLLATERAL, 5 * RTM]).await;
    let op = OutPoint { txid: t, vout: 0 };
    fx.set_locked(op, false).await;
    assert!(!fx.coins().await[0].locked);
    fx.write_state("not an outpoint");
    assert!(fx.coins().await[0].locked, "unreadable: shown locked");
    assert_eq!(
        fx.draft(SendAmount::Sats(100 * RTM)).await.unwrap_err(),
        locked_err(t, 0),
        "unreadable: fail closed"
    );
    // Unlocking again starts a fresh list.
    fx.set_locked(op, false).await;
    assert!(spends(
        &fx.draft(SendAmount::Sats(100 * RTM)).await.unwrap(),
        COLLATERAL
    ));
}

#[tokio::test]
async fn consolidation_leaves_the_locked_collateral() {
    let mut fx = Fx::hd("consolidate").await;
    fx.fund(&[COLLATERAL, RTM, RTM, RTM, RTM, RTM]).await;
    let plan = fx
        .core()
        .plan_consolidation(2_000 * RTM, None, None)
        .await
        .unwrap();
    assert_eq!(plan.coins, 5, "the five small coins only");
    assert_eq!(plan.total_in_sats, 5 * RTM);
}

#[tokio::test]
async fn a_coin_locked_after_its_consolidation_plan_is_never_signed() {
    let mut fx = Fx::hd("consollock").await;
    let t = fx.fund(&[COLLATERAL, RTM, RTM, RTM, RTM, RTM]).await;
    let op = OutPoint { txid: t, vout: 0 };
    // Unlocked first, so the collateral is a selectable coin and the plan
    // takes it (it is under the threshold, like the small coins).
    fx.set_locked(op, false).await;
    let plan = fx
        .core()
        .plan_consolidation(2_000 * RTM, None, None)
        .await
        .unwrap();
    assert_eq!(plan.coins, 6, "the unlocked collateral joins the plan");
    assert_eq!(plan.total_in_sats, COLLATERAL + 5 * RTM);
    // Locked again inside the plan's draft TTL: the confirm must refuse it
    // before anything is signed or broadcast (P6-X88b C1).
    fx.set_locked(op, true).await;
    let cap = Arc::new(Capture::default());
    rl_core::set_broadcaster(Arc::new(rl_core::RecordingBroadcaster::new(cap.clone()))).unwrap();
    assert_eq!(
        fx.core()
            .confirm_consolidation(plan.id.unwrap(), SecretString::new(PW.to_string()))
            .await
            .unwrap_err(),
        locked_err(t, 0),
        "the locked collateral is refused before signing"
    );
    assert!(cap.0.lock().unwrap().is_empty(), "nothing broadcast");
}

/// P6-X88c C1: while a consolidation is SENDING one of its coins, locking
/// that coin is refused with its own sentence (locking it now would strand
/// the consolidation — its next transaction spends it and the smartnode
/// ends). The refused lock does not persist; once the run finishes, locking
/// the coin works.
#[tokio::test]
async fn a_coin_in_a_sending_consolidation_cannot_be_locked_until_it_finishes() {
    let mut fx = Fx::hd("consolsend").await;
    let t = fx.fund(&[COLLATERAL, RTM, RTM, RTM, RTM, RTM]).await;
    let op = OutPoint { txid: t, vout: 0 };
    // Unlocked first, so the collateral is a selectable coin and the plan
    // takes it (it is under the threshold, like the small coins).
    fx.set_locked(op, false).await;
    let plan = fx
        .core()
        .plan_consolidation(2_000 * RTM, None, None)
        .await
        .unwrap();
    assert_eq!(plan.coins, 6, "the unlocked collateral joins the plan");
    assert_eq!(plan.total_in_sats, COLLATERAL + 5 * RTM);
    // The run's one broadcast blocks until released: its coins stay
    // reserved for as long as the gate is closed.
    let (gate, release) = HoldBroadcaster::new();
    rl_core::set_broadcaster(Arc::new(gate)).unwrap();
    // Begin the confirm: its round-1 coins are reserved while it signs, and
    // the run keeps them until the run ends.
    fx.core()
        .confirm_consolidation(plan.id.unwrap(), SecretString::new(PW.to_string()))
        .await
        .unwrap_or_else(|e| panic!("confirm_consolidation: {e}"));
    // While the run is sending the coin, locking it is refused with its own
    // sentence, and the lock does not persist (the coin stays unlocked).
    let e = fx.core().set_collateral_locked(op, true).await.unwrap_err();
    assert_eq!(
        e,
        CoreError::Other(
            "This coin is in a consolidation that is being sent. Lock it once that finishes."
                .into()
        ),
        "the lock is refused while the consolidation is sending the coin"
    );
    assert!(
        !fx.coins().await[0].locked,
        "the refused lock did not persist"
    );
    // Let the run finish.
    release.send(Ok(t)).unwrap();
    wait_for_run_end(&fx).await;
    // Once the run is done the coin is no longer reserved: locking works.
    fx.set_locked(op, true).await;
    assert!(fx.coins().await[0].locked, "locked once the run finished");
}

/// Poll `consolidation_status` until the run has ended (a single-round run
/// ends right after its last broadcast is recorded). A sleep between polls
/// is only a poll interval, not a fixed-duration wait.
async fn wait_for_run_end(fx: &Fx) {
    for _ in 0..300 {
        if fx
            .core()
            .consolidation_status()
            .await
            .unwrap()
            .progress
            .end
            .is_some()
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the run did not end in time");
}
