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

// P6-G07: the tests hold the crate-wide test guard across awaits on purpose
// (one runtime per process, so they run one at a time).
#![allow(clippy::await_holding_lock)]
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
    SendAmount, SendRequest, WordError,
};
use crate::broadcast::Broadcaster;
use crate::lock_state::{LockStatus, ResetKind, SPEND_WINDOW_SECS, SpendProof, test_clock};
use crate::password_reset::PasswordResetError;
use crate::second_factor::test_seam;
use crate::totp::{self, TotpSecret};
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

/// One runtime per process: take the crate-wide guard (P6-G07; it clears
/// what a panicked test left), freeze the clock, and hand back the guard.
async fn guard() -> std::sync::MutexGuard<'static, ()> {
    let g = crate::core::test_guard();
    test_clock::freeze();
    test_seam::set_clock_reference(None);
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

/// P6-X77-f1 (X77 Fable review C1): the fixture wallets are pre-funded with
/// mined coins — their first scan is settled, so clear the saved first-scan
/// flag a restore writes (the literal key must stay equal to
/// `FIRST_SCAN_PENDING_KEY` in src/send.rs; the constant is private).
fn settle_first_scan(dir: &Path) {
    WalletDb::open(wallet_path(dir))
        .unwrap()
        .settings_set("first_scan_pending", "0")
        .unwrap();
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
        // P6-X77-f1: settled fixture (see settle_first_scan).
        settle_first_scan(&dir);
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
    // P6-X51 (X38-R C1): the feature's name is 2FA everywhere.
    assert_eq!(
        w.core.open_spending_window(code).await.unwrap_err(),
        CoreError::Other("2FA is off: the password opens sending.".into())
    );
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

// ---------------------------------------------------------------------------
// P6-V17b: two-step unlock (finding 066)

/// The code the authenticator shows right now (on the test clock).
fn code_now(secret: &TotpSecret) -> SecretString {
    let step = totp::step_at(crate::lock_state::now().wall);
    SecretString::new(format!("{:06}", secret.code_at_step(step)))
}

/// Six digits that are not a valid code now (nor one step either side).
fn wrong_code(secret: &TotpSecret) -> SecretString {
    let step = totp::step_at(crate::lock_state::now().wall);
    let valid: Vec<u32> = (step - 1..=step + 1)
        .map(|s| secret.code_at_step(s))
        .collect();
    let mut c = 123_456u32;
    while valid.contains(&c) {
        c += 1;
    }
    SecretString::new(format!("{c:06}"))
}

/// A code works once: move the clock to the next one.
fn next_code() {
    test_clock::advance(30);
}

/// Turn two-step unlock on through the public calls and return the secret
/// (read back from the setup key, as an authenticator app would).
async fn enable(core: &Core) -> TotpSecret {
    let setup = core.begin_second_factor_setup().await.unwrap();
    let secret = TotpSecret::from_base32(&setup.setup_key).unwrap();
    let status = core
        .confirm_second_factor_setup(pw(), code_now(&secret))
        .await
        .unwrap_or_else(|e| panic!("confirm setup: {e}"));
    assert!(status.second_factor);
    next_code();
    secret
}

fn plain(dir: &Path) -> rl_store::SecondFactorState {
    WalletDb::open(wallet_path(dir))
        .unwrap()
        .second_factor_state()
        .unwrap()
}

fn vault(dir: &Path) -> VaultSecrets {
    WalletDb::open(wallet_path(dir))
        .unwrap()
        .load_vault(PASSWORD.as_bytes())
        .unwrap()
}

fn vault_nonce(dir: &Path) -> Vec<u8> {
    WalletDb::open(wallet_path(dir))
        .unwrap()
        .conn()
        .query_row("SELECT nonce FROM vault WHERE id = 1", [], |r| r.get(0))
        .unwrap()
}

/// A wallet made only from an imported key (no recovery words).
async fn imported_wallet(tag: &str) -> Wallet {
    let dir = fresh_dir(tag);
    let core = Core::start(cfg(&dir)).unwrap();
    let wif = rl_primitives::address::wif_encode(&[1u8; 32], true, &Params::REGTEST);
    core.restore_wallet(RestoreWallet {
        name: NAME.into(),
        password: pw(),
        source: RestoreSource::Wif(wif),
        birthday: None,
    })
    .await
    .unwrap();
    // P6-X77-f1: settled fixture (see settle_first_scan).
    settle_first_scan(&dir);
    Wallet::wire(core, dir)
}

/// Setup: the key and the QR text come back once; only a correct code plus
/// the password turns it on; a wrong code is no strike; the secret is then
/// in the vault and the hint row says so.
#[tokio::test]
async fn setup_turns_two_step_unlock_on_only_with_a_code_and_the_password() {
    let _g = guard().await;
    let w = Wallet::new("setup").await;

    let setup = w.core.begin_second_factor_setup().await.unwrap();
    assert!(
        setup
            .otpauth_uri
            .starts_with("otpauth://totp/Raptor%20Lite:locktest?secret="),
        "the QR content names the wallet"
    );
    assert_eq!(setup.setup_key.split(' ').count(), 8, "Base32 in fours");
    assert!(
        setup.reset_code.is_none(),
        "a wallet with words has no reset code"
    );
    let secret = TotpSecret::from_base32(&setup.setup_key).unwrap();
    assert!(!w.status().second_factor, "nothing is on before the code");
    assert!(vault(&w.dir).totp_secret().is_none());

    // A wrong code: refused, not counted (the secret is on the screen).
    assert_eq!(
        w.core
            .confirm_second_factor_setup(pw(), wrong_code(&secret))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWrong
    );
    assert_eq!(plain(&w.dir).failed, 0);
    // The right code but a wrong password: nothing written.
    assert_eq!(
        w.core
            .confirm_second_factor_setup(wrong_pw(), code_now(&secret))
            .await
            .unwrap_err(),
        CoreError::WrongPassword
    );
    assert!(vault(&w.dir).totp_secret().is_none());
    assert!(!w.status().second_factor);

    let status = w
        .core
        .confirm_second_factor_setup(pw(), code_now(&secret))
        .await
        .unwrap();
    assert!(status.second_factor);
    assert_eq!(status.reset_kind, ResetKind::Words);
    assert_eq!(vault(&w.dir).totp_secret(), Some(secret.as_bytes()));
    assert!(vault(&w.dir).reset_hash().is_none());
    let p = plain(&w.dir);
    assert!(p.enabled);
    assert_eq!(p.reset_kind, Some(ResetKind::Words));
    assert!(p.last_step.is_some(), "the setup code is used up");

    // Already on: a second setup is refused; so is confirming again.
    assert!(matches!(
        w.core.begin_second_factor_setup().await.unwrap_err(),
        CoreError::Other(_)
    ));
    next_code();
    assert!(matches!(
        w.core
            .confirm_second_factor_setup(pw(), code_now(&secret))
            .await
            .unwrap_err(),
        CoreError::Other(_)
    ));
    w.done().await;
}

/// A setup that is abandoned, locked away or timed out leaves two-step
/// unlock off and the vault row untouched.
#[tokio::test]
async fn an_abandoned_setup_writes_nothing() {
    let _g = guard().await;
    let w = Wallet::new("abandon").await;
    let nonce = vault_nonce(&w.dir);

    // Cancelled.
    let setup = w.core.begin_second_factor_setup().await.unwrap();
    let secret = TotpSecret::from_base32(&setup.setup_key).unwrap();
    w.core.cancel_second_factor_setup().await;
    assert!(matches!(
        w.core
            .confirm_second_factor_setup(pw(), code_now(&secret))
            .await
            .unwrap_err(),
        CoreError::Other(_)
    ));

    // Locked in the middle.
    let setup = w.core.begin_second_factor_setup().await.unwrap();
    let secret = TotpSecret::from_base32(&setup.setup_key).unwrap();
    w.core.lock().await;
    w.core.unlock(pw()).await.unwrap();
    assert!(matches!(
        w.core
            .confirm_second_factor_setup(pw(), code_now(&secret))
            .await
            .unwrap_err(),
        CoreError::Other(_)
    ));

    // Timed out (the setup page closes after five minutes).
    let setup = w.core.begin_second_factor_setup().await.unwrap();
    let secret = TotpSecret::from_base32(&setup.setup_key).unwrap();
    test_clock::advance(300);
    assert!(matches!(
        w.core
            .confirm_second_factor_setup(pw(), code_now(&secret))
            .await
            .unwrap_err(),
        CoreError::Other(_)
    ));
    // A locked wallet cannot start one.
    w.core.lock().await;
    assert_eq!(
        w.core.begin_second_factor_setup().await.unwrap_err(),
        CoreError::WalletLocked
    );

    assert_eq!(
        vault_nonce(&w.dir),
        nonce,
        "the vault row was never rewritten"
    );
    assert!(vault(&w.dir).totp_secret().is_none());
    assert!(!plain(&w.dir).enabled);
    w.core.unlock(pw()).await.unwrap();
    assert!(!w.status().second_factor);
    w.done().await;
}

/// With two-step unlock on, the password alone does not unlock — also
/// when the plain hint row was deleted (Core answers from the vault). The
/// password is judged first and a wrong one says nothing about the code.
#[tokio::test]
async fn unlock_needs_the_code_and_the_password_comes_first() {
    let _g = guard().await;
    let w = Wallet::new("unlock2fa").await;
    let secret = enable(&w.core).await;
    w.core.lock().await;
    assert!(
        w.status().second_factor,
        "the lock screen shows the code field"
    );

    assert_eq!(
        w.core.unlock(pw()).await.unwrap_err(),
        CoreError::SecondFactorRequired
    );
    assert!(!w.status().unlocked, "the wallet stays locked");
    assert_eq!(
        w.core.unlock_with_code(pw(), None).await.unwrap_err(),
        CoreError::SecondFactorRequired
    );
    let blank = Some(SecretString::new("   ".into()));
    assert_eq!(
        w.core.unlock_with_code(pw(), blank).await.unwrap_err(),
        CoreError::SecondFactorRequired
    );
    assert_eq!(plain(&w.dir).failed, 0, "a missing code is no strike");

    // The hint deleted: nothing is bypassed, and the hint comes back.
    {
        let db = WalletDb::open(wallet_path(&w.dir)).unwrap();
        db.conn().execute("DELETE FROM second_factor", []).unwrap();
    }
    assert!(!w.status().second_factor, "the hint is gone");
    assert_eq!(
        w.core.unlock(pw()).await.unwrap_err(),
        CoreError::SecondFactorRequired
    );
    assert!(!w.status().unlocked);
    assert!(w.status().second_factor, "healed from the vault");

    // A wrong password with the right code: WrongPassword, the code unused.
    let code = code_now(&secret);
    assert_eq!(
        w.core
            .unlock_with_code(wrong_pw(), Some(code.clone()))
            .await
            .unwrap_err(),
        CoreError::WrongPassword
    );
    // A wrong code: one strike, still locked.
    assert_eq!(
        w.core
            .unlock_with_code(pw(), Some(wrong_code(&secret)))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWrong
    );
    assert_eq!(plain(&w.dir).failed, 1);
    assert!(!w.status().unlocked);
    // A malformed code is a wrong code.
    assert_eq!(
        w.core
            .unlock_with_code(pw(), Some(SecretString::new("12345".into())))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWrong
    );
    assert_eq!(plain(&w.dir).failed, 2);

    // The right password and the (still unused) right code.
    let status = w.core.unlock_with_code(pw(), Some(code)).await.unwrap();
    assert!(status.unlocked);
    assert_eq!(
        status.spend_secs_left,
        Some(300),
        "the unlock opens the window"
    );
    assert_eq!(plain(&w.dir).failed, 0, "a right code clears the strikes");
    w.done().await;
}

/// A code works once. Using a still-valid code again is not a strike: it
/// answers with the seconds to wait for the next one.
#[tokio::test]
async fn a_used_code_is_refused_without_a_strike() {
    let _g = guard().await;
    let w = Wallet::new("replay").await;
    let secret = enable(&w.core).await;
    w.core.lock().await;

    let code = code_now(&secret);
    w.core
        .unlock_with_code(pw(), Some(code.clone()))
        .await
        .unwrap();
    w.core.lock().await;
    match w.core.unlock_with_code(pw(), Some(code.clone())).await {
        Err(CoreError::SecondFactorWait { seconds }) => {
            assert!(
                (1..=30).contains(&seconds),
                "until the next code: {seconds}"
            )
        }
        other => panic!("a used code must answer Wait, got {other:?}"),
    }
    assert!(!w.status().unlocked);
    assert_eq!(plain(&w.dir).failed, 0, "a used code is not a strike");
    assert_eq!(w.status().code_wait_secs, 0, "and starts no wait");

    // The same code for another purpose: also used up.
    next_code();
    let code = code_now(&secret);
    w.core
        .unlock_with_code(pw(), Some(code.clone()))
        .await
        .unwrap();
    assert!(matches!(
        w.core
            .export_words_with_code(pw(), Some(code))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWait { .. }
    ));
    next_code();
    w.core
        .export_words_with_code(pw(), Some(code_now(&secret)))
        .await
        .unwrap();
    w.done().await;
}

/// Five wrong codes start a 30-second wait; the wait is on disk, so a
/// restart does not reset it, and a right code does not shortcut it.
#[tokio::test]
async fn wrong_codes_start_a_wait_that_survives_a_restart() {
    let _g = guard().await;
    let w = Wallet::new("throttle").await;
    let secret = enable(&w.core).await;
    w.core.lock().await;

    for n in 1..=4 {
        assert_eq!(
            w.core
                .unlock_with_code(pw(), Some(wrong_code(&secret)))
                .await
                .unwrap_err(),
            CoreError::SecondFactorWrong,
            "wrong code {n}"
        );
    }
    assert_eq!(
        w.core
            .unlock_with_code(pw(), Some(wrong_code(&secret)))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWait { seconds: 30 },
        "the fifth wrong code starts the wait"
    );
    assert_eq!(w.status().code_wait_secs, 30, "readable while locked");
    // During the wait even the right code is not looked at...
    assert!(matches!(
        w.core
            .unlock_with_code(pw(), Some(code_now(&secret)))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWait { seconds: 1..=30 }
    ));
    // ...a wrong password still says so first...
    assert_eq!(
        w.core
            .unlock_with_code(wrong_pw(), Some(code_now(&secret)))
            .await
            .unwrap_err(),
        CoreError::WrongPassword
    );
    // ...and setting the wall clock forward does not shorten it in this run.
    test_clock::shift_wall(1_000);
    assert!(matches!(
        w.core
            .unlock_with_code(pw(), Some(code_now(&secret)))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWait { .. }
    ));
    test_clock::shift_wall(-1_000);

    // Restart the app: still waiting.
    let w = w.restart().await;
    assert!(w.status().code_wait_secs > 0, "the wait is saved on disk");
    assert!(matches!(
        w.core
            .unlock_with_code(pw(), Some(code_now(&secret)))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWait { .. }
    ));
    assert!(!w.status().unlocked);

    // After the wait a right code works and clears the count.
    test_clock::advance(30);
    w.core
        .unlock_with_code(pw(), Some(code_now(&secret)))
        .await
        .unwrap();
    assert_eq!(plain(&w.dir).failed, 0);
    w.core.lock().await;
    next_code();
    // The next wrong code is strike one again, not a wait.
    assert_eq!(
        w.core
            .unlock_with_code(pw(), Some(wrong_code(&secret)))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWrong
    );
    // The sixth in a row would wait 60 s: 5 more make it 6 with this one.
    for _ in 0..3 {
        let _ = w
            .core
            .unlock_with_code(pw(), Some(wrong_code(&secret)))
            .await;
    }
    assert_eq!(
        w.core
            .unlock_with_code(pw(), Some(wrong_code(&secret)))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWait { seconds: 30 }
    );
    test_clock::advance(30);
    assert_eq!(
        w.core
            .unlock_with_code(pw(), Some(wrong_code(&secret)))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWait { seconds: 60 },
        "the wait doubles"
    );
    w.done().await;
}

/// The code window through Core: the current step and one either side are
/// accepted, two steps away is refused.
#[tokio::test]
async fn codes_one_step_either_side_are_accepted() {
    let _g = guard().await;
    let w = Wallet::new("steps").await;
    let secret = enable(&w.core).await;
    let step_code = |offset: i64| {
        let step = totp::step_at(crate::lock_state::now().wall)
            .checked_add_signed(offset)
            .unwrap();
        SecretString::new(format!("{:06}", secret.code_at_step(step)))
    };
    for (offset, ok) in [(-2i64, false), (2, false), (-1, true), (1, true)] {
        w.core.lock().await;
        let res = w.core.unlock_with_code(pw(), Some(step_code(offset))).await;
        assert_eq!(res.is_ok(), ok, "offset {offset}: {res:?}");
        // Leave room for the next case: a later step was just accepted.
        test_clock::advance(120);
    }
    w.done().await;
}

/// With two-step unlock on a code opens the spending window and the
/// password does not — not through `open_spending_window`, and not through
/// the old `confirm(draft, password)`, which also can no longer unlock.
#[tokio::test]
async fn a_code_opens_the_window_and_the_password_does_not() {
    let _g = guard().await;
    let w = Wallet::new("codewindow").await;
    let secret = enable(&w.core).await;
    test_clock::advance(SPEND_WINDOW_SECS);
    assert_eq!(w.status().spend_secs_left, None);
    let d = w.draft().await;

    assert_eq!(
        w.core
            .open_spending_window(SpendProof::Password(pw()))
            .await
            .unwrap_err(),
        CoreError::SecondFactorRequired
    );
    assert_eq!(
        w.core.confirm(d.id, pw()).await.unwrap_err(),
        CoreError::SpendingWindowClosed,
        "the password does not open a window"
    );
    assert_eq!(w.status().spend_secs_left, None);
    assert_eq!(w.sent(), 0);
    assert_eq!(
        w.core
            .open_spending_window(SpendProof::Code(wrong_code(&secret)))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWrong
    );
    assert_eq!(w.status().spend_secs_left, None);

    // The code alone, no password: the window opens and the kept draft goes.
    let s = w
        .core
        .open_spending_window(SpendProof::Code(code_now(&secret)))
        .await
        .unwrap();
    assert_eq!(s.spend_secs_left, Some(300));
    w.core.confirm_unlocked(d.id).await.unwrap();
    // Inside the window the old confirm still sends (password checked).
    let d = w.draft().await;
    w.core.confirm(d.id, pw()).await.unwrap();
    assert_eq!(w.sent(), 2);
    // A second window inside the same 30 seconds waits for the next code.
    assert!(matches!(
        w.core
            .open_spending_window(SpendProof::Code(code_now(&secret)))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWait { .. }
    ));

    // Locked: the old confirm cannot unlock with the password alone.
    w.core.lock().await;
    assert_eq!(
        w.core.confirm(d.id, pw()).await.unwrap_err(),
        CoreError::SecondFactorRequired
    );
    assert!(
        !w.status().unlocked,
        "confirm must not unlock a two-step wallet"
    );
    w.done().await;
}

/// Showing the words, changing the password, turning "ask again" off and
/// turning two-step unlock off always need a code — even inside an open
/// spending window.
#[tokio::test]
async fn sensitive_actions_need_a_code_even_inside_an_open_window() {
    let _g = guard().await;
    let w = Wallet::new("sensitive").await;
    let secret = enable(&w.core).await;
    w.core
        .open_spending_window(SpendProof::Code(code_now(&secret)))
        .await
        .unwrap();
    next_code();
    assert!(w.status().spend_secs_left.is_some(), "the window is open");

    // Show words.
    assert_eq!(
        w.core.export_words(pw()).await.unwrap_err(),
        CoreError::SecondFactorRequired
    );
    assert_eq!(
        w.core
            .export_words_with_code(pw(), Some(wrong_code(&secret)))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWrong
    );
    assert_eq!(
        w.core
            .export_words_with_code(wrong_pw(), Some(code_now(&secret)))
            .await
            .unwrap_err(),
        CoreError::WrongPassword
    );
    let words = w
        .core
        .export_words_with_code(pw(), Some(code_now(&secret)))
        .await
        .unwrap();
    assert_eq!(words.join(" "), WORDS);
    next_code();

    // The switch.
    assert_eq!(
        w.core.set_ask_again(false, pw(), None).await.unwrap_err(),
        CoreError::SecondFactorRequired
    );
    assert!(w.status().ask_again);
    // A wrong code refuses the change, and its strike is saved although
    // the vault update it sat in was rolled back.
    assert_eq!(
        w.core
            .set_ask_again(false, pw(), Some(wrong_code(&secret)))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWrong
    );
    assert_eq!(plain(&w.dir).failed, 1, "the strike survives the rollback");
    assert!(w.status().ask_again && vault(&w.dir).ask_again());
    let s = w
        .core
        .set_ask_again(false, pw(), Some(code_now(&secret)))
        .await
        .unwrap();
    assert!(!s.ask_again);
    next_code();
    // Turning it back on needs the password only.
    assert!(
        w.core
            .set_ask_again(true, pw(), None)
            .await
            .unwrap()
            .ask_again
    );

    // Change password.
    let new_pw = || SecretString::new("Qm4!zT8#rLw2$".to_string());
    assert_eq!(
        w.core.change_password(pw(), new_pw()).await.unwrap_err(),
        CoreError::SecondFactorRequired
    );
    assert_eq!(
        w.core
            .change_password_with_code(pw(), new_pw(), Some(wrong_code(&secret)))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWrong
    );
    assert_eq!(plain(&w.dir).failed, 1, "the strike survives the rollback");
    assert_eq!(
        w.core
            .change_password_with_code(wrong_pw(), new_pw(), Some(code_now(&secret)))
            .await
            .unwrap_err(),
        CoreError::WrongPassword
    );
    assert!(
        vault(&w.dir).totp_secret().is_some(),
        "nothing changed so far"
    );
    w.core
        .change_password_with_code(pw(), new_pw(), Some(code_now(&secret)))
        .await
        .unwrap();
    next_code();
    w.core.lock().await;
    assert_eq!(
        w.core
            .unlock_with_code(pw(), Some(code_now(&secret)))
            .await
            .unwrap_err(),
        CoreError::WrongPassword,
        "the old password is gone"
    );
    // Two-step unlock survived the password change.
    assert_eq!(
        w.core.unlock(new_pw()).await.unwrap_err(),
        CoreError::SecondFactorRequired
    );
    w.core
        .unlock_with_code(new_pw(), Some(code_now(&secret)))
        .await
        .unwrap();
    next_code();
    w.core
        .change_password_with_code(new_pw(), pw(), Some(code_now(&secret)))
        .await
        .unwrap();
    next_code();

    // Turn two-step unlock off.
    assert_eq!(
        w.core
            .disable_second_factor(pw(), wrong_code(&secret))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWrong
    );
    assert_eq!(plain(&w.dir).failed, 1, "the strike survives the rollback");
    // Five wrong codes in a row here wait like anywhere else.
    for _ in 0..3 {
        let _ = w
            .core
            .disable_second_factor(pw(), wrong_code(&secret))
            .await;
    }
    assert_eq!(
        w.core
            .disable_second_factor(pw(), wrong_code(&secret))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWait { seconds: 30 }
    );
    assert!(matches!(
        w.core
            .disable_second_factor(pw(), code_now(&secret))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWait { .. }
    ));
    test_clock::advance(30);
    assert_eq!(
        w.core
            .disable_second_factor(wrong_pw(), code_now(&secret))
            .await
            .unwrap_err(),
        CoreError::WrongPassword
    );
    assert!(w.status().second_factor);
    let s = w
        .core
        .disable_second_factor(pw(), code_now(&secret))
        .await
        .unwrap();
    assert!(!s.second_factor);
    assert_eq!(s.second_factor_reset, None, "turned off, not reset");
    assert!(vault(&w.dir).totp_secret().is_none());
    assert_eq!(plain(&w.dir), rl_store::SecondFactorState::default());
    // Off again: everything works with the password alone, as before.
    w.core.lock().await;
    w.core.unlock(pw()).await.unwrap();
    assert_eq!(w.core.export_words(pw()).await.unwrap().join(" "), WORDS);
    assert!(matches!(
        w.core
            .disable_second_factor(pw(), code_now(&secret))
            .await
            .unwrap_err(),
        CoreError::Other(_)
    ));
    w.done().await;
}

/// P6-V17c (findings 064 + 066): with two-step unlock on, a weak new
/// password is refused before the code is judged. A wrong code costs no
/// strike, a right code is not used up, and nothing is written; the same
/// code then changes the password to a strong one.
#[tokio::test]
async fn a_weak_new_password_is_refused_before_the_code_is_judged() {
    let _g = guard().await;
    let w = Wallet::new("weakcode").await;
    let secret = enable(&w.core).await;
    next_code();
    let weak = || SecretString::new("short".to_string());
    let nonce = vault_nonce(&w.dir);

    let e = w
        .core
        .change_password_with_code(pw(), weak(), Some(wrong_code(&secret)))
        .await
        .unwrap_err();
    assert!(matches!(e, CoreError::WeakPassword(_)), "got {e:?}");
    assert_eq!(plain(&w.dir).failed, 0, "a weak password costs no strike");

    let e = w
        .core
        .change_password_with_code(pw(), weak(), Some(code_now(&secret)))
        .await
        .unwrap_err();
    assert!(matches!(e, CoreError::WeakPassword(_)), "got {e:?}");
    assert_eq!(plain(&w.dir).failed, 0);
    assert_eq!(vault_nonce(&w.dir), nonce, "nothing was written");

    // The code was not used up: it still changes the password.
    let strong = || SecretString::new("Qm4!zT8#rLw2$".to_string());
    w.core
        .change_password_with_code(pw(), strong(), Some(code_now(&secret)))
        .await
        .unwrap();
    next_code();
    w.core
        .change_password_with_code(strong(), pw(), Some(code_now(&secret)))
        .await
        .unwrap();
    w.done().await;
}

/// A wallet without two-step unlock is untouched by all of this: a code
/// passed along is ignored, and a stray hint is put right.
#[tokio::test]
async fn a_wallet_without_two_step_unlock_behaves_as_before() {
    let _g = guard().await;
    let w = Wallet::new("plain2fa").await;
    {
        let db = WalletDb::open(wallet_path(&w.dir)).unwrap();
        db.set_second_factor_hint(true, Some(ResetKind::Code))
            .unwrap();
    }
    w.core.lock().await;
    assert!(
        w.status().second_factor,
        "the planted hint shows a code field"
    );
    let any = Some(SecretString::new("000000".into()));
    let s = w.core.unlock_with_code(pw(), any).await.unwrap();
    assert!(s.unlocked && !s.second_factor);
    assert!(!plain(&w.dir).enabled, "the hint follows the vault");
    w.core.lock().await;
    w.core.unlock(pw()).await.unwrap();
    assert_eq!(w.core.export_words(pw()).await.unwrap().join(" "), WORDS);
    let d = w.draft().await;
    w.core.confirm(d.id, pw()).await.unwrap();
    w.done().await;
}

/// Lost authenticator, a wallet with recovery words: the password and the
/// words turn two-step unlock off. The wallet stays as it is (and locked);
/// the reset is recorded until two-step unlock is on again. Either input
/// wrong gives the same error and one strike.
#[tokio::test]
async fn reset_with_the_recovery_words() {
    let _g = guard().await;
    let w = Wallet::new("resetwords").await;
    let _secret = enable(&w.core).await;
    w.core.lock().await;
    let words = || SecretString::new(WORDS.to_string());
    let other_words = || {
        SecretString::new(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon \
             abandon about"
                .to_string(),
        )
    };

    // Wrong words, right password.
    assert_eq!(
        w.core
            .reset_second_factor_with_words(pw(), other_words(), None)
            .await
            .unwrap_err(),
        CoreError::SecondFactorWrong
    );
    assert_eq!(plain(&w.dir).failed, 1);
    // Right words, wrong password: the same error, one more strike.
    assert_eq!(
        w.core
            .reset_second_factor_with_words(wrong_pw(), words(), None)
            .await
            .unwrap_err(),
        CoreError::SecondFactorWrong
    );
    assert_eq!(plain(&w.dir).failed, 2);
    // Not words at all, a passphrase the wallet does not have, a reset
    // code on a words wallet: all the same failure.
    for res in [
        w.core
            .reset_second_factor_with_words(pw(), SecretString::new("not words".into()), None)
            .await,
        w.core
            .reset_second_factor_with_words(pw(), words(), Some(SecretString::new("x".into())))
            .await,
        w.core
            .reset_second_factor_with_code(
                pw(),
                SecretString::new("ABCD EFGH IJKL MNOP QRST UVWX".into()),
            )
            .await,
    ] {
        match res {
            Err(CoreError::SecondFactorWrong) | Err(CoreError::SecondFactorWait { .. }) => {}
            other => panic!("expected the one failure, got {other:?}"),
        }
    }
    assert_eq!(plain(&w.dir).failed, 5);
    assert!(
        w.status().code_wait_secs > 0,
        "failed resets wait like wrong codes"
    );
    assert!(matches!(
        w.core
            .reset_second_factor_with_words(pw(), words(), None)
            .await
            .unwrap_err(),
        CoreError::SecondFactorWait { .. }
    ));
    assert!(vault(&w.dir).totp_secret().is_some(), "still on");
    test_clock::advance(30);

    // The right password and the right words.
    w.core
        .reset_second_factor_with_words(pw(), words(), None)
        .await
        .unwrap();
    assert!(!w.status().unlocked, "a reset does not unlock");
    assert!(!w.status().second_factor);
    assert!(vault(&w.dir).totp_secret().is_none());
    assert_eq!(plain(&w.dir), rl_store::SecondFactorState::default());

    // The password alone unlocks again; nothing else changed.
    w.core.unlock(pw()).await.unwrap();
    let s = w.status();
    let (when, how) = s.second_factor_reset.expect("the reset is recorded");
    assert_eq!(how, ResetKind::Words);
    assert!(when > 1_600_000_000);
    assert_eq!(w.core.export_words(pw()).await.unwrap().join(" "), WORDS);

    // The record stays until two-step unlock is on again.
    let w = w.restart().await;
    w.core.unlock(pw()).await.unwrap();
    assert!(w.status().second_factor_reset.is_some());
    let _ = enable(&w.core).await;
    assert_eq!(w.status().second_factor_reset, None);
    assert!(vault(&w.dir).second_factor_reset().is_none());
    w.done().await;
}

/// A wallet with a BIP39 passphrase resets only with the words AND the
/// passphrase: the words must give the vault's own seed.
#[tokio::test]
async fn reset_with_words_needs_the_passphrase_of_a_passphrase_wallet() {
    let _g = guard().await;
    let dir = fresh_dir("resetpass");
    let core = Core::start(cfg(&dir)).unwrap();
    let passphrase = || Some(SecretString::new("TREZOR".to_string()));
    core.restore_wallet(RestoreWallet {
        name: NAME.into(),
        password: pw(),
        source: RestoreSource::Mnemonic {
            words: WORDS.into(),
            passphrase: passphrase(),
        },
        birthday: None,
    })
    .await
    .unwrap();
    // P6-X77-f1: settled fixture (see settle_first_scan).
    settle_first_scan(&dir);
    let w = Wallet::wire(core, dir);
    let _secret = enable(&w.core).await;
    w.core.lock().await;
    let words = || SecretString::new(WORDS.to_string());

    assert_eq!(
        w.core
            .reset_second_factor_with_words(pw(), words(), None)
            .await
            .unwrap_err(),
        CoreError::SecondFactorWrong,
        "the words without the passphrase are another wallet"
    );
    w.core
        .reset_second_factor_with_words(pw(), words(), passphrase())
        .await
        .unwrap();
    assert!(!w.status().second_factor);
    w.done().await;
}

/// Lost authenticator, a wallet made only from imported keys: setup shows
/// one reset code and stores only its hash; the password and that code
/// turn two-step unlock off. The words reset does not apply.
#[tokio::test]
async fn reset_with_the_reset_code_of_an_imported_key_wallet() {
    let _g = guard().await;
    let w = imported_wallet("resetcode").await;
    assert_eq!(w.status().reset_kind, ResetKind::Code);

    let setup = w.core.begin_second_factor_setup().await.unwrap();
    let secret = TotpSecret::from_base32(&setup.setup_key).unwrap();
    let reset_code = setup
        .reset_code
        .clone()
        .expect("a wallet without words gets one reset code");
    assert_eq!(reset_code.len(), 29, "24 characters in groups of four");
    w.core
        .confirm_second_factor_setup(pw(), code_now(&secret))
        .await
        .unwrap();
    next_code();
    let v = vault(&w.dir);
    assert!(v.reset_hash().is_some(), "only its hash is stored");
    assert_eq!(plain(&w.dir).reset_kind, Some(ResetKind::Code));
    // Neither the code nor its Base32 bytes rest in the file.
    let file = std::fs::read(wallet_path(&w.dir)).unwrap();
    let compact = reset_code.replace(' ', "");
    assert!(!file.windows(compact.len()).any(|x| x == compact.as_bytes()));

    w.core.lock().await;
    assert_eq!(w.status().reset_kind, ResetKind::Code);
    assert_eq!(
        w.core
            .reset_second_factor_with_code(
                pw(),
                SecretString::new("AAAA AAAA AAAA AAAA AAAA AAAA".into())
            )
            .await
            .unwrap_err(),
        CoreError::SecondFactorWrong
    );
    assert_eq!(
        w.core
            .reset_second_factor_with_code(wrong_pw(), SecretString::new(reset_code.to_string()))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWrong
    );
    assert_eq!(
        w.core
            .reset_second_factor_with_words(pw(), SecretString::new(WORDS.to_string()), None)
            .await
            .unwrap_err(),
        CoreError::SecondFactorWrong,
        "no words in this wallet"
    );
    assert_eq!(plain(&w.dir).failed, 3);

    // Typed in lower case with hyphens: the same code.
    let typed = reset_code.to_lowercase().replace(' ', "-");
    w.core
        .reset_second_factor_with_code(pw(), SecretString::new(typed))
        .await
        .unwrap();
    assert!(!w.status().second_factor && !w.status().unlocked);
    w.core.unlock(pw()).await.unwrap();
    assert_eq!(
        w.status().second_factor_reset.map(|(_, how)| how),
        Some(ResetKind::Code)
    );

    // Each new setup makes a new code; the old one is dead.
    let setup2 = w.core.begin_second_factor_setup().await.unwrap();
    let secret2 = TotpSecret::from_base32(&setup2.setup_key).unwrap();
    assert_ne!(
        setup2.reset_code.as_ref().map(|c| c.as_str()),
        Some(reset_code.as_str())
    );
    w.core
        .confirm_second_factor_setup(pw(), code_now(&secret2))
        .await
        .unwrap();
    w.core.lock().await;
    assert_eq!(
        w.core
            .reset_second_factor_with_code(pw(), SecretString::new(reset_code.to_string()))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWrong
    );
    w.done().await;
}

/// A reset on a wallet whose two-step unlock is off has nothing to do, and
/// restoring from the words always gives a wallet with it off.
#[tokio::test]
async fn restoring_from_words_gives_a_wallet_without_two_step_unlock() {
    let _g = guard().await;
    let w = Wallet::new("restore-a").await;
    let _secret = enable(&w.core).await;
    assert!(w.status().second_factor);
    w.done().await;

    // The same words, restored into a new wallet file: no code anywhere.
    let w = Wallet::new("restore-b").await;
    assert!(!w.status().second_factor);
    w.core.lock().await;
    w.core.unlock(pw()).await.unwrap();
    assert!(matches!(
        w.core
            .reset_second_factor_with_words(pw(), SecretString::new(WORDS.to_string()), None)
            .await
            .unwrap_err(),
        CoreError::Other(_)
    ));
    w.done().await;
}

/// The clock message replaces "wrong code" only after a code failed, and
/// only when the block time really points at the clock: the PC behind the
/// newest block, or more than an hour ahead of a synced tip. A right code
/// never sees it.
#[tokio::test]
async fn the_clock_message_only_after_a_wrong_code() {
    let _g = guard().await;
    let w = Wallet::new("clock").await;
    let secret = enable(&w.core).await;
    w.core.lock().await;
    let pc = || crate::lock_state::now().wall;
    let attempt = |code: SecretString| w.core.unlock_with_code(pw(), Some(code));

    // The PC two hours behind the newest block.
    test_seam::set_clock_reference(Some((Some(pc() + 7_200), false)));
    assert_eq!(
        attempt(wrong_code(&secret)).await.unwrap_err(),
        CoreError::ClockOff
    );
    // The PC two hours ahead of a synced tip.
    test_seam::set_clock_reference(Some((Some(pc() - 7_200), true)));
    assert_eq!(
        attempt(wrong_code(&secret)).await.unwrap_err(),
        CoreError::ClockOff
    );
    assert_eq!(plain(&w.dir).failed, 2, "it is still a strike");
    // A 30-minute-old tip is normal: the code was simply wrong.
    test_seam::set_clock_reference(Some((Some(pc() - 1_800), true)));
    assert_eq!(
        attempt(wrong_code(&secret)).await.unwrap_err(),
        CoreError::SecondFactorWrong
    );
    // Not synced and a three-day-old tip: no claim about the clock.
    test_seam::set_clock_reference(Some((Some(pc() - 3 * 86_400), false)));
    assert_eq!(
        attempt(wrong_code(&secret)).await.unwrap_err(),
        CoreError::SecondFactorWrong
    );
    // A right code is accepted whatever the block time says.
    test_seam::set_clock_reference(Some((Some(pc() + 7_200), false)));
    attempt(code_now(&secret)).await.unwrap();
    assert_eq!(plain(&w.dir).failed, 0);
    test_seam::set_clock_reference(None);
    w.done().await;
}

/// No block time known (a fresh wallet that never synced): a wrong code is
/// a wrong code. This runs on the real reference, without the test seam.
#[tokio::test]
async fn without_a_block_time_a_wrong_code_is_just_wrong() {
    let _g = guard().await;
    let w = Wallet::new("noclockref").await;
    let secret = enable(&w.core).await;
    w.core.lock().await;
    assert_eq!(
        w.core
            .unlock_with_code(pw(), Some(wrong_code(&secret)))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWrong
    );
    // With the ledger's own record saying the newest block is two hours in
    // the PC's future, the real reference is used.
    {
        let db = WalletDb::open(wallet_path(&w.dir)).unwrap();
        let future = crate::lock_state::now().wall + 7_200;
        db.settings_set("ledger.header_times", &format!("100:5,101:{future}"))
            .unwrap();
    }
    assert_eq!(
        w.core
            .unlock_with_code(pw(), Some(wrong_code(&secret)))
            .await
            .unwrap_err(),
        CoreError::ClockOff
    );
    w.done().await;
}

// ---------------------------------------------------------------------------
// P6-V17-F1: the security review's fixes (P6-V17-R)

/// Make every write to `table` fail (reads still work): a trigger on its
/// own connection, as a read-only or full disk would for that table.
fn block_writes(dir: &Path, table: &str) {
    let db = WalletDb::open(wallet_path(dir)).unwrap();
    db.conn()
        .execute_batch(&format!(
            "CREATE TRIGGER rl_test_block_{table}_insert BEFORE INSERT ON {table} \
             BEGIN SELECT RAISE(ABORT, 'writes blocked by the test'); END; \
             CREATE TRIGGER rl_test_block_{table}_update BEFORE UPDATE ON {table} \
             BEGIN SELECT RAISE(ABORT, 'writes blocked by the test'); END;"
        ))
        .unwrap();
}

fn unblock_writes(dir: &Path, table: &str) {
    let db = WalletDb::open(wallet_path(dir)).unwrap();
    db.conn()
        .execute_batch(&format!(
            "DROP TRIGGER rl_test_block_{table}_insert; \
             DROP TRIGGER rl_test_block_{table}_update;"
        ))
        .unwrap();
}

/// Review C: when the strike cannot be written, a wrong code still counts
/// in memory. Five wrong codes give the wait, as with a writable file, and
/// the error is the code's own, never a store error.
#[tokio::test]
async fn wrong_codes_count_in_memory_when_the_strike_cannot_be_written() {
    let _g = guard().await;
    let w = Wallet::new("strike-blocked").await;
    let secret = enable(&w.core).await;
    w.core.lock().await;
    block_writes(&w.dir, "second_factor");

    for n in 1..=4 {
        assert_eq!(
            w.core
                .unlock_with_code(pw(), Some(wrong_code(&secret)))
                .await
                .unwrap_err(),
            CoreError::SecondFactorWrong,
            "wrong code {n}"
        );
    }
    assert_eq!(
        w.core
            .unlock_with_code(pw(), Some(wrong_code(&secret)))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWait { seconds: 30 },
        "the fifth wrong code starts the wait"
    );
    assert!(matches!(
        w.core
            .unlock_with_code(pw(), Some(code_now(&secret)))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWait { seconds: 1..=30 }
    ));
    assert_eq!(plain(&w.dir).failed, 0, "nothing reached the file");
    unblock_writes(&w.dir, "second_factor");
    w.done().await;
}

/// Review A: an accepted code is used up only when the vault write it
/// allowed is committed. A failed write leaves the code unused (the same
/// code then works) and the vault as it was.
#[tokio::test]
async fn an_accepted_code_is_not_used_up_when_the_vault_write_fails() {
    let _g = guard().await;
    let w = Wallet::new("write-fails").await;
    let secret = enable(&w.core).await;
    let before = plain(&w.dir);
    let nonce = vault_nonce(&w.dir);
    block_writes(&w.dir, "vault");

    assert!(matches!(
        w.core
            .disable_second_factor(pw(), code_now(&secret))
            .await
            .unwrap_err(),
        CoreError::Other(_)
    ));
    assert_eq!(plain(&w.dir), before, "the code is not used up");
    assert_eq!(vault_nonce(&w.dir), nonce, "the vault is untouched");
    assert!(w.status().second_factor);

    unblock_writes(&w.dir, "vault");
    let s = w
        .core
        .disable_second_factor(pw(), code_now(&secret))
        .await
        .unwrap();
    assert!(!s.second_factor, "the same code works once the write can");
    w.done().await;
}

// ---------------------------------------------------------------------------
// P6-X140: a forgotten password, reset with the recovery words

const NEW_PASSWORD: &str = "Qw7&rT4!bNx2$";

fn secret(s: &str) -> SecretString {
    SecretString::new(s.to_string())
}

async fn reset(w: &Wallet, words: &str, new: &str) -> Result<(), PasswordResetError> {
    w.core
        .reset_password_with_words(secret(words), None, secret(new))
        .await
}

/// The words set a new password on a locked wallet: the old password is
/// gone, the new one opens it, and keys, coins and labels are the same. It
/// stays locked, also over a restart.
#[tokio::test]
async fn the_recovery_words_set_a_new_password() {
    let _g = guard().await;
    let w = Wallet::new("pwreset").await;
    let addr = w.core.receive_address(None).await;
    w.core
        .set_label(addr.clone(), Some("my label".into()), false)
        .await
        .unwrap();
    let balance = w.core.snapshot().balances;
    assert!(balance.confirmed_sats >= 100 * RTM);
    w.core.lock().await;
    assert!(w.status().words_reset_password);

    reset(&w, &format!("  {}  ", WORDS.to_uppercase()), NEW_PASSWORD)
        .await
        .expect_err("the caller normalizes; Core takes the BIP39 form only");
    reset(&w, WORDS, NEW_PASSWORD).await.unwrap();
    assert!(!w.status().unlocked, "still locked");
    assert_eq!(w.core.unlock(pw()).await, Err(CoreError::WrongPassword));
    let w = w.restart().await;
    assert_eq!(w.core.unlock(pw()).await, Err(CoreError::WrongPassword));
    w.core.unlock(secret(NEW_PASSWORD)).await.unwrap();
    // The unlock itself checks that the new vault's words give the wallet's
    // own account key; the funded address is still the wallet's.
    assert!(w.core.receive_address(None).await != addr, "the next one");
    assert_eq!(w.core.snapshot().balances, balance, "the same coins");
    let label: String = WalletDb::open(wallet_path(&w.dir))
        .unwrap()
        .conn()
        .query_row("SELECT label FROM address_book", [], |r| r.get(0))
        .unwrap();
    assert_eq!(label, "my label");
    let words = w.core.export_words(secret(NEW_PASSWORD)).await.unwrap();
    assert!(words.join(" ") == WORDS, "the same words");
    let after = WalletDb::open(wallet_path(&w.dir))
        .unwrap()
        .load_vault(NEW_PASSWORD.as_bytes())
        .unwrap();
    assert!(after.account_xpub().is_some(), "bound as a new wallet is");
    assert!(after.second_factor_reset().is_none(), "2FA was not on");
    let draft = w.draft().await;
    w.core
        .confirm(draft.id, secret(NEW_PASSWORD))
        .await
        .unwrap();
    assert_eq!(w.sent(), 1, "it sends");
    w.done().await;
}

/// Everything that must not change the vault: other words, words that are
/// none, a weak password, an unlocked wallet, a changed wallet file.
#[tokio::test]
async fn a_refused_password_reset_changes_nothing() {
    let _g = guard().await;
    let w = Wallet::new("pwresetno").await;
    let before = vault_nonce(&w.dir);
    assert!(matches!(
        reset(&w, WORDS, NEW_PASSWORD).await,
        Err(PasswordResetError::Core(CoreError::Other(_)))
    ));
    w.core.lock().await;
    let other = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
    for (words, want) in [
        (other, PasswordResetError::NotThisWallet),
        ("", PasswordResetError::Words(WordError::Count)),
        (
            "legal winner thank",
            PasswordResetError::Words(WordError::Count),
        ),
        (
            &WORDS.replace("yellow", "zoo"),
            PasswordResetError::Words(WordError::Checksum),
        ),
        (
            &WORDS.replace("wave", "wavy"),
            PasswordResetError::Words(WordError::Unknown { position: 4 }),
        ),
    ] {
        assert_eq!(reset(&w, words, NEW_PASSWORD).await, Err(want));
    }
    assert_eq!(
        w.core
            .reset_password_with_words(secret(WORDS), Some(secret("x")), secret(NEW_PASSWORD))
            .await,
        Err(PasswordResetError::NotThisWallet),
        "a passphrase this wallet does not have"
    );
    for weak in ["", "short", "Password123!", NAME] {
        assert!(
            matches!(
                reset(&w, WORDS, weak).await,
                Err(PasswordResetError::Core(CoreError::WeakPassword(_)))
            ),
            "{weak:?}"
        );
    }
    // A planted account row (another wallet's): the owner's words no longer
    // match it, and neither do they overwrite anything.
    let row = |x: &str| {
        WalletDb::open(wallet_path(&w.dir))
            .unwrap()
            .conn()
            .execute("UPDATE keys SET xpub = ?1", [x])
            .unwrap();
    };
    let own = vault(&w.dir).account_xpub().unwrap().to_owned();
    let m = rl_wallet::keys::Mnemonic::from_words(other).unwrap();
    let kc = rl_wallet::keys::Keychain::from_mnemonic(&m, "", &Params::REGTEST).unwrap();
    row(&kc.xpub_for_account(0).unwrap().to_string());
    assert_eq!(
        reset(&w, WORDS, NEW_PASSWORD).await,
        Err(PasswordResetError::NotThisWallet)
    );
    row(&own);
    // A vault row that cannot be written.
    block_writes(&w.dir, "vault");
    assert!(matches!(
        reset(&w, WORDS, NEW_PASSWORD).await,
        Err(PasswordResetError::Core(CoreError::Other(_)))
    ));
    unblock_writes(&w.dir, "vault");
    assert_eq!(vault_nonce(&w.dir), before, "nothing was written");
    w.core.unlock(pw()).await.unwrap();
    w.done().await;
}

/// The reset ends two-step unlock, also while a wrong-code wait runs, and
/// the Security page can say so.
#[tokio::test]
async fn a_password_reset_turns_two_step_unlock_off() {
    let _g = guard().await;
    let w = Wallet::new("pwreset2fa").await;
    let key = enable(&w.core).await;
    w.core.lock().await;
    for _ in 0..5 {
        let _ = w
            .core
            .unlock_with_code(pw(), Some(wrong_code(&key)))
            .await
            .unwrap_err();
    }
    assert!(w.status().code_wait_secs > 0);
    assert!(plain(&w.dir).enabled);
    reset(&w, WORDS, NEW_PASSWORD).await.unwrap();
    let st = w.status();
    assert!(!st.second_factor && !st.unlocked && st.code_wait_secs == 0);
    assert_eq!(plain(&w.dir), rl_store::SecondFactorState::default());
    w.core.unlock(secret(NEW_PASSWORD)).await.unwrap();
    assert!(matches!(
        w.status().second_factor_reset,
        Some((_, ResetKind::Words))
    ));
    // It can be turned on again with the new password.
    let setup = w.core.begin_second_factor_setup().await.unwrap();
    let key = TotpSecret::from_base32(&setup.setup_key).unwrap();
    let st = w
        .core
        .confirm_second_factor_setup(secret(NEW_PASSWORD), code_now(&key))
        .await
        .unwrap();
    assert!(st.second_factor && st.second_factor_reset.is_none());
    w.done().await;
}

/// A wallet with a passphrase needs it: the words alone are another wallet.
#[tokio::test]
async fn a_password_reset_needs_the_passphrase_of_a_passphrase_wallet() {
    let _g = guard().await;
    let dir = fresh_dir("pwresetpass");
    let core = Core::start(cfg(&dir)).unwrap();
    core.restore_wallet(RestoreWallet {
        name: NAME.into(),
        password: pw(),
        source: RestoreSource::Mnemonic {
            words: WORDS.into(),
            passphrase: Some(secret("TREZOR")),
        },
        birthday: None,
    })
    .await
    .unwrap();
    settle_first_scan(&dir);
    let w = Wallet::wire(core, dir);
    w.core.lock().await;
    assert_eq!(
        reset(&w, WORDS, NEW_PASSWORD).await,
        Err(PasswordResetError::NotThisWallet)
    );
    w.core
        .reset_password_with_words(secret(WORDS), Some(secret("TREZOR")), secret(NEW_PASSWORD))
        .await
        .unwrap();
    assert_eq!(w.core.unlock(pw()).await, Err(CoreError::WrongPassword));
    w.core.unlock(secret(NEW_PASSWORD)).await.unwrap();
    w.done().await;
}

/// A watch-only wallet (made from an account key) takes its own words: they
/// prove more than its file holds. From then on it is their full wallet.
#[tokio::test]
async fn a_watch_only_wallet_takes_its_own_words() {
    let _g = guard().await;
    let dir = fresh_dir("pwresetxpub");
    let core = Core::start(cfg(&dir)).unwrap();
    let xpub = rl_wallet::keys::Keychain::from_mnemonic(
        &rl_wallet::keys::Mnemonic::from_words(WORDS).unwrap(),
        "",
        &Params::REGTEST,
    )
    .unwrap()
    .xpub_for_account(0)
    .unwrap()
    .to_string();
    core.restore_wallet(RestoreWallet {
        name: NAME.into(),
        password: pw(),
        source: RestoreSource::Xpub(xpub),
        birthday: None,
    })
    .await
    .unwrap();
    settle_first_scan(&dir);
    let w = Wallet::wire(core, dir);
    w.core.lock().await;
    assert!(w.status().words_reset_password);
    reset(&w, WORDS, NEW_PASSWORD).await.unwrap();
    let w = w.restart().await;
    assert_eq!(w.core.unlock(pw()).await, Err(CoreError::WrongPassword));
    w.core.unlock(secret(NEW_PASSWORD)).await.unwrap();
    let words = w.core.export_words(secret(NEW_PASSWORD)).await.unwrap();
    assert!(words.join(" ") == WORDS, "the words are in it now");
    w.done().await;
}

/// Keys the words cannot bring back are never overwritten: a wallet made
/// from a private key, and one with words AND an imported key.
#[tokio::test]
async fn a_wallet_with_imported_keys_is_never_reset() {
    let _g = guard().await;
    let w = imported_wallet("pwresetwif").await;
    w.core.lock().await;
    assert!(!w.status().words_reset_password);
    let before = vault_nonce(&w.dir);
    assert_eq!(
        reset(&w, WORDS, NEW_PASSWORD).await,
        Err(PasswordResetError::NotPossible)
    );
    assert_eq!(vault_nonce(&w.dir), before);
    w.done().await;

    let w = Wallet::new("pwresetmixed").await;
    w.core.lock().await;
    let wif = rl_primitives::address::wif_encode(&[1u8; 32], true, &Params::REGTEST);
    {
        let db = WalletDb::open(wallet_path(&w.dir)).unwrap();
        let xpub = vault(&w.dir).account_xpub().map(str::to_owned);
        let mut secrets = VaultSecrets::new(WORDS, "", vec![wif.into_bytes()]);
        secrets.set_account_xpub(xpub);
        db.store_vault_with_params(PASSWORD.as_bytes(), &secrets, &LIGHT_KDF)
            .unwrap();
    }
    // The first unlock registers the imported key's address, as for every
    // wallet that holds one.
    w.core.unlock(pw()).await.unwrap();
    w.core.lock().await;
    assert!(!w.status().words_reset_password);
    assert_eq!(
        reset(&w, WORDS, NEW_PASSWORD).await,
        Err(PasswordResetError::NotPossible)
    );
    assert_eq!(vault(&w.dir).imported_wifs().len(), 1, "the key is there");
    w.done().await;
}
