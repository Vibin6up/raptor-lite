//! In-crate tests of the lock state machine through the public `Core` API
//! (cards P6-V17a and P6-V17b; findings 011 and 066).
//!
//! They live inside the crate, not under `tests/`, because the spending
//! window is five minutes and the wrong-code wait up to fifteen: the tests
//! move a test-only clock ([`crate::lock_state::test_clock`]) that is not
//! compiled into the shipped library.
//!
//! `Core` keeps one process-wide runtime slot: every test takes [`guard`],
//! which also clears a runtime a panicked test left behind and freezes the
//! clock: time passes only when a test advances it, so the exact-second
//! checks hold on a slow or busy machine.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use rl_primitives::hash::Hash256;
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_store::vault::KdfParams;
use rl_store::{VaultSecrets, WalletDb};
use rl_wallet::ledger::{Ledger, LedgerEvent};

use crate::api::{
    Core, CoreConfig, CoreError, CreateWallet, Draft, RestoreSource, RestoreWallet, SecretString,
    SendAmount, SendRequest,
};
use crate::broadcast::Broadcaster;
use crate::lock_state::{LockStatus, ResetKind, SPEND_WINDOW_SECS, SpendProof, test_clock};
use crate::{Address, Chain, Params};

/// A published BIP39 vector (test data), for the wallets restored here.
const WORDS: &str = "legal winner thank year wave sausage worth useful legal winner thank yellow";
const NAME: &str = "locktest";
const PASSWORD: &str = "Zx9!kQ2#mVp7$";
const RTM: u64 = 100_000_000;
/// A light KDF for the test vaults: these tests open the vault dozens of
/// times, and the envelope records its own parameters.
const LIGHT_KDF: KdfParams = KdfParams {
    m_kib: 8_192,
    t: 1,
    p: 1,
};

static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// One runtime per process: serialize, clear what a panicked test left
/// (its runtime and its clock), and hand back the guard.
async fn guard() -> tokio::sync::MutexGuard<'static, ()> {
    let g = TEST_LOCK.lock().await;
    crate::core::shutdown();
    crate::core::test_reset();
    test_clock::reset();
    test_clock::freeze();
    g
}

fn fresh_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!("rl-lock-{tag}-{}-{nanos}", std::process::id()));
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

fn pw() -> SecretString {
    SecretString::new(PASSWORD.to_string())
}

fn wrong_pw() -> SecretString {
    SecretString::new("Not-the-password-9!".to_string())
}

fn wallet_path(dir: &Path) -> PathBuf {
    dir.join("regtest")
        .join("wallets")
        .join(format!("{NAME}.sqlite"))
}

/// Records what it was asked to broadcast and answers with the txid.
#[derive(Default)]
struct FakeBroadcaster {
    sent: Mutex<Vec<Txid>>,
}

impl Broadcaster for FakeBroadcaster {
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> Pin<Box<dyn Future<Output = Result<Txid, CoreError>> + Send + 'a>> {
        Box::pin(async move {
            let id = tx.txid();
            self.sent.lock().unwrap().push(id);
            Ok(id)
        })
    }
}

/// A started core with a wallet restored from [`WORDS`] (so two of them
/// hold the same keys), unlocked, funded with one mined coin, a fake
/// broadcaster wired. The vault is re-stored under the light KDF with its
/// xpub binding kept.
struct Wallet {
    core: Core,
    dir: PathBuf,
    sent: Arc<FakeBroadcaster>,
}

impl Wallet {
    async fn new(tag: &str) -> Self {
        let dir = fresh_dir(tag);
        let core = Core::start(cfg(&dir)).unwrap_or_else(|e| panic!("Core::start: {e}"));
        let info = core
            .restore_wallet(RestoreWallet {
                name: NAME.into(),
                password: pw(),
                source: RestoreSource::Mnemonic {
                    words: WORDS.into(),
                    passphrase: None,
                },
                birthday: None,
            })
            .await
            .unwrap_or_else(|e| panic!("restore_wallet: {e}"));
        {
            let db = WalletDb::open(wallet_path(&dir)).unwrap();
            let mut secrets = VaultSecrets::new(WORDS, "", Vec::new());
            secrets.set_account_xpub(info.xpub.clone());
            db.store_vault_with_params(PASSWORD.as_bytes(), &secrets, &LIGHT_KDF)
                .unwrap();
        }
        let w = Self::wire(core, dir);
        let addr = w.core.receive_address(None).await;
        w.fund(&addr, 100 * RTM);
        w
    }

    fn wire(core: Core, dir: PathBuf) -> Self {
        let sent = Arc::new(FakeBroadcaster::default());
        crate::core::set_broadcaster(sent.clone()).unwrap();
        Self { core, dir, sent }
    }

    /// Stop the core and start it again on the same data dir (locked).
    async fn restart(self) -> Self {
        let Self { core, dir, .. } = self;
        core.shutdown().await;
        let core = Core::start(cfg(&dir)).unwrap_or_else(|e| panic!("Core::start again: {e}"));
        Self::wire(core, dir)
    }

    /// Record a mined coin paying `addr` in the wallet's ledger.
    fn fund(&self, addr: &Address, amount_sats: u64) {
        let h160 = match addr {
            Address::P2pkh(h) => *h,
            other => panic!("P2PKH-only test: {other:?}"),
        };
        let mut script = vec![0x76u8, 0xa9, 0x14];
        script.extend_from_slice(h160.as_bytes());
        script.push(0x88);
        script.push(0xac);
        let tx = RawTx {
            version: 1,
            tx_type: 0,
            inputs: vec![TxIn {
                prev_out: OutPoint {
                    txid: Hash256::ZERO,
                    vout: 0,
                },
                script_sig: vec![],
                sequence: 0xFFFF_FFFF,
            }],
            outputs: vec![TxOut {
                value: amount_sats,
                script,
            }],
            nlocktime: 0,
            extra_payload: vec![],
        };
        let path = wallet_path(&self.dir);
        let mut ledger = Ledger::open(&path, Params::REGTEST)
            .unwrap_or_else(|e| panic!("ledger open {}: {e}", path.display()));
        ledger
            .apply(&LedgerEvent::Mined {
                tx,
                height: 100,
                block_hash: Hash256::of(b"lock-test-block"),
            })
            .unwrap_or_else(|e| panic!("apply Mined: {e}"));
        ledger
            .apply(&LedgerEvent::Tip {
                height: 100,
                pow_verified_through: 100,
                chainlocked_height: None,
            })
            .unwrap_or_else(|e| panic!("apply Tip: {e}"));
    }

    /// A fresh draft sending 1 RTM to a foreign address.
    async fn draft(&self) -> Draft {
        self.core
            .draft_send(SendRequest {
                to: Address::p2pkh(rl_primitives::hash::Hash160::of(&[0xAB_u8; 20])),
                amount: SendAmount::Sats(RTM),
                label: None,
                fee_rate_sats_per_vb: None,
                future: None,
            })
            .await
            .unwrap_or_else(|e| panic!("draft_send: {e}"))
    }

    fn status(&self) -> LockStatus {
        self.core.lock_status()
    }

    fn sent(&self) -> usize {
        self.sent.sent.lock().unwrap().len()
    }

    async fn done(self) {
        self.core.shutdown().await;
        test_clock::reset();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ---------------------------------------------------------------------------
// P6-V17a: the spending window and the switch (finding 011)

/// The status call through the wallet's life: no wallet, created (unlocked,
/// window open by D1), locked, unlocked again.
#[tokio::test]
async fn status_follows_create_lock_and_unlock() {
    let _g = guard().await;
    let dir = fresh_dir("status");
    let core = Core::start(cfg(&dir)).unwrap();
    assert_eq!(core.lock_status(), LockStatus::default(), "no wallet yet");
    assert!(!core.lock_status().exists);

    core.create_wallet(CreateWallet {
        name: NAME.into(),
        password: pw(),
        passphrase: None,
    })
    .await
    .unwrap();
    let s = core.lock_status();
    assert!(s.exists && s.unlocked);
    assert!(s.ask_again, "ask again is on by default");
    assert!(!s.second_factor);
    assert_eq!(s.reset_kind, ResetKind::Words);
    assert_eq!(s.code_wait_secs, 0);
    assert_eq!(s.second_factor_reset, None);
    assert_eq!(
        s.spend_secs_left,
        Some(300),
        "a create presents the password: the window opens (D1)"
    );

    test_clock::advance(120);
    assert_eq!(core.lock_status().spend_secs_left, Some(180));
    core.lock().await;
    let s = core.lock_status();
    assert!(s.exists && !s.unlocked);
    assert!(s.ask_again, "a locked wallet always reports ask again");
    assert_eq!(s.spend_secs_left, None, "a lock closes the window");

    // The unlock opens a NEW window (D1): the full five minutes, not what
    // was left of the one the lock closed.
    core.unlock(pw()).await.unwrap();
    assert_eq!(core.lock_status().spend_secs_left, Some(300));
    // Unlocking again while unlocked presents the password again: 5:00.
    test_clock::advance(60);
    core.unlock(pw()).await.unwrap();
    assert_eq!(core.lock_status().spend_secs_left, Some(300));
    assert_eq!(core.wallet_status().unlocked, core.lock_status().unlocked);

    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A locked wallet does not send: `WalletLocked`, whatever the draft.
#[tokio::test]
async fn confirm_unlocked_refuses_a_locked_wallet() {
    let _g = guard().await;
    let w = Wallet::new("locked").await;
    let d = w.draft().await;
    w.core.lock().await;
    assert_eq!(
        w.core.confirm_unlocked(d.id).await.unwrap_err(),
        CoreError::WalletLocked
    );
    assert_eq!(w.sent(), 0);
    w.done().await;
}

/// The window's edges: at 299 seconds a send goes out with nothing more
/// asked; at 300 it is refused with `SpendingWindowClosed` and the draft
/// survives, so the same draft goes out once the window is opened again.
#[tokio::test]
async fn a_send_inside_the_window_goes_out_and_one_after_it_is_refused() {
    let _g = guard().await;
    let w = Wallet::new("edges").await;
    assert_eq!(w.status().spend_secs_left, Some(300));

    test_clock::advance(SPEND_WINDOW_SECS - 1);
    assert_eq!(w.status().spend_secs_left, Some(1));
    let d1 = w.draft().await;
    let txid = w.core.confirm_unlocked(d1.id).await.unwrap();
    assert_eq!(*w.sent.sent.lock().unwrap(), vec![txid]);

    let d2 = w.draft().await;
    test_clock::advance(1);
    assert_eq!(w.status().spend_secs_left, None, "five minutes are up");
    assert_eq!(
        w.core.confirm_unlocked(d2.id).await.unwrap_err(),
        CoreError::SpendingWindowClosed
    );
    assert_eq!(w.sent(), 1, "nothing was signed or sent");
    // The refusal kept the draft: asking again says the same, not UnknownDraft.
    assert_eq!(
        w.core.confirm_unlocked(d2.id).await.unwrap_err(),
        CoreError::SpendingWindowClosed
    );

    let s = w
        .core
        .open_spending_window(SpendProof::Password(pw()))
        .await
        .unwrap();
    assert_eq!(s.spend_secs_left, Some(300));
    w.core.confirm_unlocked(d2.id).await.unwrap();
    assert_eq!(w.sent(), 2, "the kept draft went out");
    // A confirmed draft is consumed.
    assert_eq!(
        w.core.confirm_unlocked(d2.id).await.unwrap_err(),
        CoreError::UnknownDraft
    );
    w.done().await;
}

/// The window has its own timer: sends share it and never extend it.
#[tokio::test]
async fn sends_share_one_window_and_do_not_extend_it() {
    let _g = guard().await;
    let w = Wallet::new("share").await;
    test_clock::advance(100);
    let d = w.draft().await;
    w.core.confirm_unlocked(d.id).await.unwrap();
    assert_eq!(w.status().spend_secs_left, Some(200), "a send adds no time");

    test_clock::advance(100);
    let d = w.draft().await;
    w.core.confirm_unlocked(d.id).await.unwrap();
    assert_eq!(w.status().spend_secs_left, Some(100));
    // Drafting, reading the status and other calls add none either.
    let _ = w.core.current_receive_address().await.unwrap();
    assert_eq!(w.status().spend_secs_left, Some(100));

    test_clock::advance(100);
    let d = w.draft().await;
    assert_eq!(
        w.core.confirm_unlocked(d.id).await.unwrap_err(),
        CoreError::SpendingWindowClosed
    );
    assert_eq!(w.sent(), 2);
    w.done().await;
}

/// A lock closes the window and drops every draft: a draft made before the
/// lock is never confirmable after the next unlock, by either confirm call.
#[tokio::test]
async fn a_lock_closes_the_window_and_drops_drafts() {
    let _g = guard().await;
    let w = Wallet::new("lockdrops").await;
    let d1 = w.draft().await;
    let d2 = w.draft().await;
    w.core.lock().await;
    assert_eq!(w.status().spend_secs_left, None);

    w.core.unlock(pw()).await.unwrap();
    assert_eq!(
        w.core.confirm_unlocked(d1.id).await.unwrap_err(),
        CoreError::UnknownDraft
    );
    assert_eq!(
        w.core.confirm(d2.id, pw()).await.unwrap_err(),
        CoreError::UnknownDraft
    );
    assert_eq!(w.sent(), 0);
    w.done().await;
}

/// With two-step unlock off the password opens the window. A wrong one
/// opens nothing; a code is not a proof here; a locked wallet has no
/// window to open.
#[tokio::test]
async fn the_password_opens_the_window() {
    let _g = guard().await;
    let w = Wallet::new("pwopens").await;
    test_clock::advance(SPEND_WINDOW_SECS);
    assert_eq!(w.status().spend_secs_left, None);

    assert_eq!(
        w.core
            .open_spending_window(SpendProof::Password(wrong_pw()))
            .await
            .unwrap_err(),
        CoreError::WrongPassword
    );
    assert_eq!(w.status().spend_secs_left, None);
    let code = SpendProof::Code(SecretString::new("123456".into()));
    assert!(matches!(
        w.core.open_spending_window(code).await.unwrap_err(),
        CoreError::Other(_)
    ));
    assert_eq!(w.status().spend_secs_left, None);

    let s = w
        .core
        .open_spending_window(SpendProof::Password(pw()))
        .await
        .unwrap();
    assert_eq!(s.spend_secs_left, Some(300));
    // A fresh proof restarts the full five minutes.
    test_clock::advance(250);
    let s = w
        .core
        .open_spending_window(SpendProof::Password(pw()))
        .await
        .unwrap();
    assert_eq!(s.spend_secs_left, Some(300));

    w.core.lock().await;
    assert_eq!(
        w.core
            .open_spending_window(SpendProof::Password(pw()))
            .await
            .unwrap_err(),
        CoreError::WalletLocked
    );
    w.done().await;
}

/// The old `confirm(draft, password)` keeps working for a wallet without
/// two-step unlock: the password is checked first, a right one sends and
/// (being the proof that opens the window) opens it.
#[tokio::test]
async fn confirm_with_the_password_still_sends_and_opens_the_window() {
    let _g = guard().await;
    let w = Wallet::new("legacy").await;
    test_clock::advance(400);
    let d = w.draft().await;

    assert_eq!(
        w.core.confirm(d.id, wrong_pw()).await.unwrap_err(),
        CoreError::WrongPassword
    );
    assert_eq!(w.sent(), 0);
    assert_eq!(
        w.status().spend_secs_left,
        None,
        "a wrong password opens nothing"
    );

    w.core.confirm(d.id, pw()).await.unwrap();
    assert_eq!(w.sent(), 1);
    assert_eq!(w.status().spend_secs_left, Some(300));
    // The next send inside the window needs nothing.
    let d = w.draft().await;
    w.core.confirm_unlocked(d.id).await.unwrap();
    assert_eq!(w.sent(), 2);
    w.done().await;
}

/// `confirm_unlocked` signs exactly what `confirm` with the right password
/// signs: two wallets with the same keys and the same coin produce the
/// same transaction id.
#[tokio::test]
async fn confirm_unlocked_signs_the_same_transaction_as_confirm() {
    let _g = guard().await;
    let a = Wallet::new("same-a").await;
    let d = a.draft().await;
    let with_password = a.core.confirm(d.id, pw()).await.unwrap();
    a.done().await;

    let b = Wallet::new("same-b").await;
    let d = b.draft().await;
    let unlocked = b.core.confirm_unlocked(d.id).await.unwrap();
    b.done().await;

    assert_eq!(unlocked, with_password);
}

/// "Ask again before sending". Turning it off needs the password; then an
/// unlocked wallet sends at any age and there is no window. The switch
/// survives a restart (it is in the vault). Turning it back on needs the
/// password too and hands out no window.
#[tokio::test]
async fn the_ask_again_switch() {
    let _g = guard().await;
    let w = Wallet::new("switch").await;

    assert_eq!(
        w.core
            .set_ask_again(false, wrong_pw(), None)
            .await
            .unwrap_err(),
        CoreError::WrongPassword
    );
    assert!(w.status().ask_again, "a wrong password changes nothing");

    let s = w.core.set_ask_again(false, pw(), None).await.unwrap();
    assert!(!s.ask_again);
    assert_eq!(
        s.spend_secs_left, None,
        "no window exists with the switch off"
    );

    test_clock::advance(10_000);
    let d = w.draft().await;
    w.core.confirm_unlocked(d.id).await.unwrap();
    assert_eq!(w.sent(), 1, "an unlocked wallet sends until it locks");
    // Nothing to open: Ok, and still no window.
    let s = w
        .core
        .open_spending_window(SpendProof::Password(pw()))
        .await
        .unwrap();
    assert_eq!(s.spend_secs_left, None);

    // It is stored in the vault: a restart keeps it, a locked wallet does
    // not reveal it.
    let w = w.restart().await;
    assert!(w.status().ask_again, "locked: always reported as on");
    assert_eq!(
        w.core.set_ask_again(true, pw(), None).await.unwrap_err(),
        CoreError::WalletLocked
    );
    w.core.unlock(pw()).await.unwrap();
    let s = w.status();
    assert!(!s.ask_again, "the switch survived the restart");
    assert_eq!(s.spend_secs_left, None);
    let d = w.draft().await;
    w.core.confirm_unlocked(d.id).await.unwrap();

    // Back on: the password again, and the next send asks.
    assert_eq!(
        w.core
            .set_ask_again(true, wrong_pw(), None)
            .await
            .unwrap_err(),
        CoreError::WrongPassword
    );
    assert!(!w.status().ask_again);
    let s = w.core.set_ask_again(true, pw(), None).await.unwrap();
    assert!(s.ask_again);
    assert_eq!(s.spend_secs_left, None, "turning it on hands out no window");
    let d = w.draft().await;
    assert_eq!(
        w.core.confirm_unlocked(d.id).await.unwrap_err(),
        CoreError::SpendingWindowClosed
    );
    w.core
        .open_spending_window(SpendProof::Password(pw()))
        .await
        .unwrap();
    w.core.confirm_unlocked(d.id).await.unwrap();
    w.done().await;
}

/// The switch cannot be flipped by editing the plain parts of the wallet
/// file: no plain setting and no plain row is consulted.
#[tokio::test]
async fn plain_settings_cannot_turn_the_switch_off() {
    let _g = guard().await;
    let w = Wallet::new("plain").await;
    {
        let db = WalletDb::open(wallet_path(&w.dir)).unwrap();
        for key in [
            "ask_again",
            "spend_ask_again",
            "settings/ask_again",
            "settings/spend_ask_again",
            "lock/ask_again",
        ] {
            for value in ["off", "0", "false"] {
                db.settings_set(key, value).unwrap();
            }
        }
        db.conn().execute("DELETE FROM second_factor", []).unwrap();
    }
    assert!(w.status().ask_again);
    test_clock::advance(SPEND_WINDOW_SECS);
    let d = w.draft().await;
    assert_eq!(
        w.core.confirm_unlocked(d.id).await.unwrap_err(),
        CoreError::SpendingWindowClosed
    );
    // The same after a restart.
    let w = w.restart().await;
    w.core.unlock(pw()).await.unwrap();
    assert!(w.status().ask_again);
    test_clock::advance(SPEND_WINDOW_SECS);
    let d = w.draft().await;
    assert_eq!(
        w.core.confirm_unlocked(d.id).await.unwrap_err(),
        CoreError::SpendingWindowClosed
    );
    assert_eq!(w.sent(), 0);
    w.done().await;
}

/// Both clocks count. A machine that slept past the limit (only the wall
/// clock moved) finds the window closed; a wall clock set back does not
/// hold it open.
#[tokio::test]
async fn sleep_closes_the_window_and_a_clock_set_back_does_not_hold_it() {
    let _g = guard().await;
    let w = Wallet::new("clocks").await;
    test_clock::shift_wall(300);
    assert_eq!(w.status().spend_secs_left, None, "slept through it");
    let d = w.draft().await;
    assert_eq!(
        w.core.confirm_unlocked(d.id).await.unwrap_err(),
        CoreError::SpendingWindowClosed
    );

    w.core
        .open_spending_window(SpendProof::Password(pw()))
        .await
        .unwrap();
    test_clock::advance(299);
    test_clock::shift_wall(-100_000);
    assert_eq!(w.status().spend_secs_left, Some(1));
    test_clock::advance(1);
    assert_eq!(w.status().spend_secs_left, None);
    assert_eq!(
        w.core.confirm_unlocked(d.id).await.unwrap_err(),
        CoreError::SpendingWindowClosed
    );
    w.done().await;
}
