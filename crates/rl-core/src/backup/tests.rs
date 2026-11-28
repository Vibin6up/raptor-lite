//! P6-V23 (finding 065 part A): the encrypted wallet-file backup and its
//! restore, through the public `Core` calls.
//!
//! In-crate (not under `tests/`) for the same reason as `lock_tests`: the
//! two-step unlock checks move the test-only clock, and the midway-failure
//! check uses a test-only seam. Every test takes the crate-wide guard (one
//! runtime per process). The wallets are funded by writing mined coins
//! into their ledgers, as `lock_tests` does: no network.

// The tests hold the crate-wide test guard across awaits on purpose (one
// runtime per process, so they run one at a time).
#![allow(clippy::await_holding_lock)]
#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};

use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_wallet::keys::{Keychain, Mnemonic};
use rl_wallet::ledger::{Ledger, LedgerEvent};

use super::test_seam;
use crate::api::{
    Balances, Core, CoreConfig, CoreError, HistoryQuery, ReceiveAddress, RestoreSource,
    RestoreWallet, SecretString,
};
use crate::lock_state::{SpendProof, test_clock};
use crate::totp::{self, TotpSecret};
use crate::{Address, Chain, Params};

/// Published BIP39 vectors (test data): two different wallets.
const WORDS: &str = "legal winner thank year wave sausage worth useful legal winner thank yellow";
const OTHER_WORDS: &str =
    "letter advice cage absurd amount doctor acoustic avoid letter advice cage above";
/// The shared 12+ character test password (P6-V09 rule).
const PASSWORD: &str = "Kp4!zW9#mQ2x";
const RTM: u64 = 100_000_000;

async fn guard() -> std::sync::MutexGuard<'static, ()> {
    let g = crate::core::test_guard();
    test_clock::freeze();
    crate::second_factor::test_seam::set_clock_reference(None);
    test_seam::fail_midway(false);
    test_seam::appear_midway(None);
    test_seam::reset_scratch_copies();
    g
}

/// P6-X29 (delta review a3 GPT F9): the refused file never reached
/// SQLite. The restore's scratch copy is the first file SQLite opens, so
/// none may have been made — an ordering check, not only the end state (a
/// scratch copy made and removed again leaves an empty folder too).
fn assert_sqlite_never_saw_it(what: &str) {
    assert_eq!(
        test_seam::scratch_copies(),
        0,
        "{what}: a scratch copy was made before the file was authenticated"
    );
}

fn fresh_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!("rl-v23-{tag}-{}-{nanos}", std::process::id()));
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

fn wallets_dir(dir: &Path) -> PathBuf {
    dir.join("regtest").join("wallets")
}

/// The names in a folder, sorted.
fn entries(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// The wallet files in a data folder (`*.sqlite`), and whether a restore
/// scratch file is there.
fn wallet_files(dir: &Path) -> Vec<String> {
    let all = entries(&wallets_dir(dir));
    assert!(
        !all.iter().any(|n| n.starts_with(".restore-")),
        "a restore scratch file was left: {all:?}"
    );
    all.into_iter().filter(|n| n.ends_with(".sqlite")).collect()
}

#[cfg(unix)]
fn assert_owner_only(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "{} is {mode:o}, want 600", path.display());
}

#[cfg(not(unix))]
fn assert_owner_only(_path: &Path) {}

/// Start a core in a fresh data folder with `words` restored as `name`
/// (unlocked, the spending window open).
async fn words_wallet(tag: &str, name: &str, words: &str) -> (Core, PathBuf) {
    let dir = fresh_dir(tag);
    let core = Core::start(cfg(&dir)).unwrap_or_else(|e| panic!("Core::start: {e}"));
    core.restore_wallet(RestoreWallet {
        name: name.into(),
        password: pw(),
        source: RestoreSource::Mnemonic {
            words: words.into(),
            passphrase: None,
        },
        birthday: None,
    })
    .await
    .unwrap_or_else(|e| panic!("restore_wallet: {e}"));
    (core, dir)
}

/// Record a mined coin paying `addr` at `height` in the wallet's ledger.
fn fund(dir: &Path, name: &str, addr: &Address, amount_sats: u64, height: u64) {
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
                txid: Hash256::of(&height.to_le_bytes()),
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
    let path = wallets_dir(dir).join(format!("{name}.sqlite"));
    let mut ledger = Ledger::open(&path, Params::REGTEST).unwrap();
    ledger
        .apply(&LedgerEvent::Mined {
            tx,
            height,
            block_hash: Hash256::of(format!("v23-block-{height}").as_bytes()),
        })
        .unwrap();
    ledger
        .apply(&LedgerEvent::Tip {
            height,
            pow_verified_through: height,
            chainlocked_height: None,
        })
        .unwrap();
}

/// What a restore must bring back.
#[derive(Debug, PartialEq)]
struct Facts {
    addresses: Vec<ReceiveAddress>,
    own_labels: Vec<(Address, String)>,
    address_book: Vec<(Address, String)>,
    balances: Balances,
    history: Vec<(Txid, i64)>,
}

impl Facts {
    async fn read(core: &Core) -> Self {
        Self {
            addresses: core.receive_addresses(0, 100).await.unwrap(),
            own_labels: core.own_labels().await,
            address_book: core.address_book().await,
            balances: core.snapshot().balances,
            history: core
                .history(HistoryQuery::default())
                .await
                .into_iter()
                .map(|t| (t.txid, t.net_sats))
                .collect(),
        }
    }
}

/// The code the authenticator shows now (on the test clock).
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

/// Turn two-step unlock on through the public calls; return the secret.
async fn enable(core: &Core) -> TotpSecret {
    let setup = core.begin_second_factor_setup().await.unwrap();
    let secret = TotpSecret::from_base32(&setup.setup_key).unwrap();
    core.confirm_second_factor_setup(pw(), code_now(&secret))
        .await
        .unwrap_or_else(|e| panic!("confirm setup: {e}"));
    test_clock::advance(30);
    secret
}

async fn done(core: Core, dirs: &[&Path]) {
    core.shutdown().await;
    test_clock::reset();
    test_seam::fail_midway(false);
    for d in dirs {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// Back up the wallet `name` of a fresh core, shut it down, and hand back
/// the backup file (in a folder of its own).
async fn backup_of(tag: &str, name: &str, words: &str) -> (PathBuf, PathBuf) {
    let (core, dir) = words_wallet(tag, name, words).await;
    let out = fresh_dir(&format!("{tag}-out"));
    let dest = out.join(format!("{name}.rlbackup"));
    core.backup_wallet(dest.clone(), pw(), None)
        .await
        .unwrap_or_else(|e| panic!("backup_wallet: {e}"));
    done(core, &[&dir]).await;
    (out, dest)
}

// ---------------------------------------------------------------------------
// The round trip

/// A funded, labelled wallet backed up and restored under a new name in a
/// fresh data folder brings back the same addresses, labels, balance and
/// history; the restored wallet comes up locked and opens with the
/// password; the backup file and the placed wallet are owner-only.
#[tokio::test]
async fn a_backup_restores_under_a_new_name_with_the_same_wallet() {
    let _g = guard().await;
    let (core, dir) = words_wallet("rt", "alpha", WORDS).await;
    let a0 = core.receive_address(None).await;
    fund(&dir, "alpha", &a0, 5 * RTM, 100);
    let a1 = core.new_receive_address().await.unwrap();
    fund(&dir, "alpha", &a1, 7 * RTM, 101);
    core.set_label(a1.clone(), Some("Savings".into()), false)
        .await
        .unwrap();
    let friend = Address::p2pkh(Hash160::of(&[0xCD_u8; 20]));
    core.set_label(friend, Some("Friend".into()), false)
        .await
        .unwrap();
    let before = Facts::read(&core).await;
    let b = before.balances;
    assert_eq!(
        b.confirmed_sats + b.unconfirmed_sats,
        12 * RTM,
        "{before:?}"
    );
    assert_eq!(before.history.len(), 2, "{before:?}");
    assert!(before.addresses.len() >= 2, "{before:?}");
    assert!(!before.own_labels.is_empty(), "{before:?}");
    assert!(!before.address_book.is_empty(), "{before:?}");
    assert!(core.wallet_status().unlocked);

    let out = fresh_dir("rt-out");
    let dest = out.join("alpha.rlbackup");
    let info = core.backup_wallet(dest.clone(), pw(), None).await.unwrap();
    assert_eq!(info.wallet_name, "alpha");
    assert_eq!(info.bytes, std::fs::metadata(&dest).unwrap().len());
    assert_owner_only(&dest);
    assert_eq!(entries(&out), vec!["alpha.rlbackup"], "no temporary file");
    done(core, &[&dir]).await;

    let dir2 = fresh_dir("rt-dst");
    let core = Core::start(cfg(&dir2)).unwrap();
    let restored = core
        .restore_backup(dest.clone(), "beta".into(), pw())
        .await
        .unwrap();
    assert_eq!(restored.name, "beta");
    assert!(restored.words.is_none());
    assert!(restored.xpub.is_some());
    let status = core.lock_status();
    assert!(
        status.exists && !status.unlocked,
        "a restore comes up locked"
    );
    assert_eq!(status.spend_secs_left, None);
    assert_eq!(wallet_files(&dir2), vec!["beta.sqlite"]);
    assert_owner_only(&wallets_dir(&dir2).join("beta.sqlite"));
    assert_eq!(Facts::read(&core).await, before);

    core.unlock(pw()).await.unwrap();
    assert!(core.wallet_status().unlocked);
    assert_eq!(Facts::read(&core).await, before);
    done(core, &[&dir2, &out]).await;
}

// ---------------------------------------------------------------------------
// backup_wallet refusals

/// The password is asked every time: while unlocked (with the spending
/// window open) and while locked. A wrong or empty one is `WrongPassword`
/// and writes nothing; the backup does not unlock.
#[tokio::test]
async fn the_backup_asks_the_password_every_time() {
    let _g = guard().await;
    let (core, dir) = words_wallet("pw", "alpha", WORDS).await;
    let out = fresh_dir("pw-out");
    let dest = out.join("alpha.rlbackup");
    assert!(core.lock_status().unlocked);
    assert!(core.lock_status().spend_secs_left.is_some(), "window open");

    for bad in [wrong_pw(), SecretString::new(String::new())] {
        assert_eq!(
            core.backup_wallet(dest.clone(), bad, None)
                .await
                .unwrap_err(),
            CoreError::WrongPassword
        );
        assert!(entries(&out).is_empty(), "nothing written");
    }
    core.backup_wallet(dest.clone(), pw(), None).await.unwrap();
    assert_owner_only(&dest);

    core.lock().await;
    let dest2 = out.join("locked.rlbackup");
    assert_eq!(
        core.backup_wallet(dest2.clone(), wrong_pw(), None)
            .await
            .unwrap_err(),
        CoreError::WrongPassword
    );
    assert!(!dest2.exists());
    core.backup_wallet(dest2.clone(), pw(), None).await.unwrap();
    assert!(!core.lock_status().unlocked, "a backup does not unlock");
    assert_eq!(entries(&out), vec!["alpha.rlbackup", "locked.rlbackup"]);
    done(core, &[&dir, &out]).await;
}

/// With two-step unlock on, the code is needed too — even inside an open
/// spending window — in the PLAN order: no code `SecondFactorRequired`, a
/// wrong code `SecondFactorWrong`, a wrong password with a right code
/// `WrongPassword`; then the right pair works.
#[tokio::test]
async fn with_two_step_unlock_the_backup_needs_the_code() {
    let _g = guard().await;
    let (core, dir) = words_wallet("2fa", "alpha", WORDS).await;
    let secret = enable(&core).await;
    core.open_spending_window(SpendProof::Code(code_now(&secret)))
        .await
        .unwrap();
    test_clock::advance(30);
    assert!(core.lock_status().spend_secs_left.is_some(), "window open");
    let out = fresh_dir("2fa-out");
    let dest = out.join("alpha.rlbackup");

    assert_eq!(
        core.backup_wallet(dest.clone(), pw(), None)
            .await
            .unwrap_err(),
        CoreError::SecondFactorRequired
    );
    assert_eq!(
        core.backup_wallet(dest.clone(), pw(), Some(wrong_code(&secret)))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWrong
    );
    assert_eq!(
        core.backup_wallet(dest.clone(), wrong_pw(), Some(code_now(&secret)))
            .await
            .unwrap_err(),
        CoreError::WrongPassword
    );
    assert!(entries(&out).is_empty(), "nothing written");
    core.backup_wallet(dest.clone(), pw(), Some(code_now(&secret)))
        .await
        .unwrap();
    assert!(dest.is_file());
    done(core, &[&dir, &out]).await;
}

/// A file that is already there is never written over (nor a dangling
/// link followed): `BackupFileExists`, the file untouched, no temporary
/// file left.
#[tokio::test]
async fn the_backup_never_writes_over_a_file() {
    let _g = guard().await;
    let (core, dir) = words_wallet("exists", "alpha", WORDS).await;
    let out = fresh_dir("exists-out");
    let dest = out.join("alpha.rlbackup");
    std::fs::write(&dest, b"keep me").unwrap();
    assert_eq!(
        core.backup_wallet(dest.clone(), pw(), None)
            .await
            .unwrap_err(),
        CoreError::BackupFileExists
    );
    assert_eq!(std::fs::read(&dest).unwrap(), b"keep me");
    assert_eq!(entries(&out), vec!["alpha.rlbackup"]);

    #[cfg(unix)]
    {
        let link = out.join("link.rlbackup");
        std::os::unix::fs::symlink(out.join("elsewhere"), &link).unwrap();
        assert_eq!(
            core.backup_wallet(link, pw(), None).await.unwrap_err(),
            CoreError::BackupFileExists
        );
        assert_eq!(entries(&out), vec!["alpha.rlbackup", "link.rlbackup"]);
    }
    done(core, &[&dir, &out]).await;
}

/// P6-X43 (fix-check a3 F3): a file that appears at the target while the
/// backup is being written (free at the first check, there at the move)
/// is never replaced: `BackupFileExists`, that file's bytes kept, no
/// temporary file left, and the next free name still works. Red: `rename`
/// in place of the hard link in `place_new` (the late file is replaced).
#[tokio::test]
async fn a_file_that_appears_while_the_backup_is_written_is_kept() {
    let _g = guard().await;
    let (core, dir) = words_wallet("late", "alpha", WORDS).await;
    let out = fresh_dir("late-out");
    let dest = out.join("alpha.rlbackup");

    test_seam::appear_midway(Some(dest.clone()));
    let err = core
        .backup_wallet(dest.clone(), pw(), None)
        .await
        .unwrap_err();
    assert_eq!(err, CoreError::BackupFileExists);
    assert_eq!(
        std::fs::read(&dest).unwrap(),
        test_seam::LATE_FILE,
        "the late file was replaced"
    );
    assert_eq!(entries(&out), vec!["alpha.rlbackup"], "a temporary file");

    let other = out.join("beta.rlbackup");
    core.backup_wallet(other.clone(), pw(), None).await.unwrap();
    assert_ne!(std::fs::read(&other).unwrap(), test_seam::LATE_FILE);
    done(core, &[&dir, &out]).await;
}

/// An error midway (after the file is written, before it is moved into
/// place) and an error at the start (a folder that does not exist) leave
/// nothing behind, and the error names no path.
#[tokio::test]
async fn an_error_midway_leaves_no_file_behind() {
    let _g = guard().await;
    let (core, dir) = words_wallet("midway", "alpha", WORDS).await;
    let out = fresh_dir("midway-out");
    let dest = out.join("alpha.rlbackup");

    test_seam::fail_midway(true);
    let err = core
        .backup_wallet(dest.clone(), pw(), None)
        .await
        .unwrap_err();
    test_seam::fail_midway(false);
    assert!(matches!(err, CoreError::Io(_)), "{err:?}");
    assert!(entries(&out).is_empty(), "left: {:?}", entries(&out));

    let missing = out.join("no-such-folder").join("alpha.rlbackup");
    let err = core.backup_wallet(missing, pw(), None).await.unwrap_err();
    assert!(matches!(err, CoreError::Io(_)), "{err:?}");
    let text = err.to_string();
    assert!(
        !text.contains("no-such-folder") && !text.contains(&*out.to_string_lossy()),
        "the error names a path: {text}"
    );
    assert!(entries(&out).is_empty());

    core.backup_wallet(dest.clone(), pw(), None).await.unwrap();
    assert_eq!(entries(&out), vec!["alpha.rlbackup"]);
    done(core, &[&dir, &out]).await;
}

/// P6-X29 (delta review a3 F1): a target inside the data folder (a second
/// `*.sqlite` beside the wallet, a new name at the folder's root, a folder
/// not made yet, a dangling link into it) is `BackupInDataFolder` before
/// the password is judged: a wrong password gets the same answer, so no
/// KDF ran and no code was asked. Nothing is written, the text names no
/// path, the folder still holds one wallet and starts again, and a target
/// outside is written. Red: no data-folder check in `backup_wallet` (the
/// copy lands in `wallets/` and the next start refuses the folder).
#[tokio::test]
async fn a_backup_into_the_data_folder_is_refused_before_the_password() {
    let _g = guard().await;
    let (core, dir) = words_wallet("datadir", "alpha", WORDS).await;
    let out = fresh_dir("datadir-out");
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut targets = vec![
        wallets_dir(&dir).join("alpha-copy.sqlite"),
        dir.join("alpha.rlbackup"),
        dir.join("regtest").join("not-yet").join("alpha.rlbackup"),
    ];
    #[cfg(unix)]
    {
        let dangling = out.join("later.rlbackup");
        std::os::unix::fs::symlink(wallets_dir(&dir).join("later.sqlite"), &dangling).unwrap();
        targets.push(dangling);
    }
    let wallet_dir_entries = entries(&wallets_dir(&dir));
    for t in &targets {
        for (which, password) in [("right", pw()), ("wrong", wrong_pw())] {
            let err = core
                .backup_wallet(t.clone(), password, None)
                .await
                .unwrap_err();
            assert_eq!(
                err,
                CoreError::BackupInDataFolder,
                "{which} password: {}",
                t.display()
            );
            let text = err.to_string();
            assert!(
                !text.contains(&*dir.to_string_lossy()) && !text.contains(&*out.to_string_lossy()),
                "the error names a path: {text}"
            );
        }
    }
    assert_eq!(
        entries(&wallets_dir(&dir)),
        wallet_dir_entries,
        "nothing written"
    );
    assert_eq!(wallet_files(&dir), vec!["alpha.sqlite"]);
    assert!(!dir.join("alpha.rlbackup").exists());
    // Locking and the code are untouched: the wallet stays unlocked.
    assert!(core.lock_status().unlocked);
    core.shutdown().await;

    let core = Core::start(cfg(&dir)).unwrap_or_else(|e| panic!("the folder starts again: {e}"));
    let dest = out.join("alpha.rlbackup");
    core.backup_wallet(dest.clone(), pw(), None).await.unwrap();
    assert!(dest.is_file(), "a target outside is written");
    done(core, &[&dir, &out]).await;
}

/// KDF runs started with the wallet's cost profile (rl-store's test
/// counter). The Core tests run one at a time, so a difference is this
/// test's own.
fn kdf_runs() -> u64 {
    rl_store::vault::kdf_runs_with(&rl_store::vault::KdfParams::current())
}

/// P6-X43 (fix-check a3 Fable F5 = GPT F5): the refusal comes before the
/// gate, observed and not inferred. With two-step unlock on, a right
/// password and a valid code for a target in the data folder start no KDF
/// run, and the code is not used up: the same code then makes a backup
/// outside (a code Core accepted once is refused the second time). Red:
/// the data-folder check moved below `authorize` (a KDF run is counted,
/// and the second call answers `SecondFactorWait`).
#[tokio::test]
async fn a_refused_target_runs_no_kdf_and_uses_no_code() {
    let _g = guard().await;
    let (core, dir) = words_wallet("nokdf", "alpha", WORDS).await;
    let secret = enable(&core).await;
    let out = fresh_dir("nokdf-out");
    let inside = wallets_dir(&dir).join("alpha-copy.sqlite");

    // Up to three tries: a test outside the Core guard may derive a key
    // with the same profile at that moment. A refusal that runs the KDF
    // counts one on every try.
    let mut before = kdf_runs();
    for attempt in 1..=3 {
        before = kdf_runs();
        assert_eq!(
            core.backup_wallet(inside.clone(), pw(), Some(code_now(&secret)))
                .await
                .unwrap_err(),
            CoreError::BackupInDataFolder
        );
        if kdf_runs() == before {
            break;
        }
        assert!(attempt < 3, "a KDF run for a refused target");
    }
    assert!(!inside.exists());

    // The clock stands still: this is the same code again.
    let dest = out.join("alpha.rlbackup");
    core.backup_wallet(dest.clone(), pw(), Some(code_now(&secret)))
        .await
        .unwrap_or_else(|e| panic!("the code was used up by the refusal: {e}"));
    assert!(dest.is_file());
    // The counter sees this wallet's runs, and the code is used now. Two
    // at least: `authorize`'s vault run and the envelope's own (P6-X51,
    // X43-R C3: one alone would let a vault on another profile pass).
    assert!(
        kdf_runs() >= before + 2,
        "the counter missed the vault's or the envelope's KDF run"
    );
    assert!(matches!(
        core.backup_wallet(out.join("again.rlbackup"), pw(), Some(code_now(&secret)))
            .await
            .unwrap_err(),
        CoreError::SecondFactorWait { .. }
    ));
    done(core, &[&dir, &out]).await;
}

/// P6-X43 (fix-check a3 F1): the wallets folder, or the whole chain
/// folder, may be a link to a place outside the data folder (moved to
/// another disk). A target there is beside the live wallet whichever name
/// reaches it: through the link or by the real folder. Each is
/// `BackupInDataFolder` before the password is judged, nothing is written,
/// and the folder starts again with its one wallet. Red: the target
/// compared with the data folder's root only (both names resolve outside
/// it: the copy is written and the next start refuses two wallet files).
#[cfg(unix)]
#[tokio::test]
async fn a_backup_beside_a_linked_wallets_or_chain_folder_is_refused() {
    let _g = guard().await;
    for linked in ["wallets", "chain"] {
        let (core, dir) = words_wallet(&format!("link-{linked}"), "alpha", WORDS).await;
        core.shutdown().await;
        let disk = fresh_dir(&format!("link-{linked}-disk"));
        let chain = dir.join("regtest");
        // Move the folder to the "other disk" and link it back.
        let (from, real) = if linked == "wallets" {
            (wallets_dir(&dir), disk.join("wallets"))
        } else {
            (chain.clone(), disk.join("regtest"))
        };
        std::fs::rename(&from, &real).unwrap();
        std::os::unix::fs::symlink(&real, &from).unwrap();
        let real_wallets = if linked == "wallets" {
            real.clone()
        } else {
            real.join("wallets")
        };
        let core = Core::start(cfg(&dir)).unwrap_or_else(|e| panic!("start ({linked}): {e}"));
        let before = entries(&real_wallets);

        let mut targets = vec![
            wallets_dir(&dir).join("alpha-copy.sqlite"),
            real_wallets.join("alpha-copy.sqlite"),
            real_wallets.join("not-yet").join("alpha.rlbackup"),
        ];
        if linked == "chain" {
            targets.push(real.join("alpha.rlbackup"));
        }
        for t in &targets {
            for (which, password) in [("right", pw()), ("wrong", wrong_pw())] {
                let err = core
                    .backup_wallet(t.clone(), password, None)
                    .await
                    .unwrap_err();
                assert_eq!(
                    err,
                    CoreError::BackupInDataFolder,
                    "{linked}, {which} password: {}",
                    t.display()
                );
                let text = err.to_string();
                assert!(
                    !text.contains(&*dir.to_string_lossy())
                        && !text.contains(&*disk.to_string_lossy()),
                    "the error names a path: {text}"
                );
            }
        }
        assert_eq!(entries(&real_wallets), before, "nothing written ({linked})");
        assert_eq!(wallet_files(&dir), vec!["alpha.sqlite"], "{linked}");
        core.shutdown().await;

        let core =
            Core::start(cfg(&dir)).unwrap_or_else(|e| panic!("starts again ({linked}): {e}"));
        // A folder beside the moved one, on the same "disk", is fine.
        let dest = disk.join("alpha.rlbackup");
        core.backup_wallet(dest.clone(), pw(), None).await.unwrap();
        assert!(dest.is_file(), "a target outside is written");
        done(core, &[&dir, &disk]).await;
    }
}

/// P6-X13 item 1 (moved from rl-gui with the guard, P6-X29): Windows
/// paths, checked on any host: case-insensitive, either slash, with or
/// without `\\?\` / `\\?\UNC\`. A data folder that can't be resolved (a
/// link loop) counts as inside: fail closed.
#[test]
fn windows_paths_compare_without_case_or_verbatim_prefix() {
    use super::within;
    let data = Path::new(r"C:\Users\Me\AppData\Roaming\Raptor Lite");
    let yes = [
        r"\\?\C:\Users\Me\AppData\Roaming\Raptor Lite\wallets\a.sqlite",
        r"c:\users\me\appdata\roaming\raptor lite\x.csv",
        r"C:/Users/Me/AppData/Roaming/RAPTOR LITE",
    ];
    for p in yes {
        assert!(within(Path::new(p), data, true), "{p}");
    }
    let no = [
        r"C:\Users\Me\AppData\Roaming\Raptor Lite Backups\x.csv",
        r"C:\Users\Me\Documents\x.csv",
        r"D:\Users\Me\AppData\Roaming\Raptor Lite\x.csv",
    ];
    for p in no {
        assert!(!within(Path::new(p), data, true), "{p}");
    }
    let unc = Path::new(r"\\srv\share\RL");
    assert!(within(Path::new(r"\\?\UNC\srv\share\rl\x.csv"), unc, true));
    assert!(!within(Path::new(r"\\?\UNC\srv\other\rl\x.csv"), unc, true));
    assert!(
        !within(Path::new(r"C:\x"), Path::new(""), true),
        "no parent"
    );
    #[cfg(unix)]
    {
        let d = fresh_dir("loop");
        let a = d.join("a");
        std::os::unix::fs::symlink(d.join("b"), &a).unwrap();
        std::os::unix::fs::symlink(&a, d.join("b")).unwrap();
        assert!(
            super::in_data_folder(&std::env::temp_dir().join("x.rlbackup"), &a),
            "an unresolvable data folder refuses"
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}

/// P6-X51 (X43-R C1 and its note): the one rule the backup, the app's
/// Save dialogs and the CLI share. The data folder, the chain folder and
/// the wallets folder each count, by their own name or by the real place
/// a link puts them; so does a wallet file that is itself a link (its
/// real path and the -wal/-shm beside it), while a new name beside that
/// real file is fine. The linked chain folder counts also while the app
/// runs on the other chain (P6-X51b, X51-R C1). A wallets folder that
/// can't be listed refuses. Red:
/// `in_data_folder` as before (root only): every target outside the
/// root's real path answers `false`.
#[cfg(unix)]
#[test]
fn in_data_folder_counts_linked_wallets_chain_and_wallet_file() {
    use std::fs::Permissions;
    use std::os::unix::fs::{PermissionsExt, symlink};
    let root = fresh_dir("x51-rule");
    let data = root.join("data");
    let disk = root.join("disk");
    let (real_chain, real_file_dir) = (disk.join("regtest"), disk.join("files"));
    let real_wallets = real_chain.join("wallets");
    std::fs::create_dir_all(&real_wallets).unwrap();
    std::fs::create_dir_all(&real_file_dir).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    // The chain folder lives on the "other disk"; one wallet file in it
    // is a link to a third folder.
    symlink(&real_chain, data.join("regtest")).unwrap();
    std::fs::write(real_wallets.join("alpha.sqlite"), b"db").unwrap();
    let beta = real_file_dir.join("beta.sqlite");
    std::fs::write(&beta, b"db").unwrap();
    symlink(&beta, real_wallets.join("beta.sqlite")).unwrap();
    let inside = |p: &Path| super::in_data_folder(p, &data);

    for p in [
        data.join("x.csv"),
        data.join("regtest").join("x.csv"),
        real_chain.join("x.csv"),
        real_chain.join("not-yet").join("x.csv"),
        real_wallets.join("alpha.sqlite"),
        real_wallets.join("copy.sqlite"),
        beta.clone(),
        real_file_dir.join("beta.sqlite-wal"),
        real_file_dir.join("beta.sqlite-shm"),
    ] {
        assert!(inside(&p), "inside: {}", p.display());
    }
    for p in [
        disk.join("x.csv"),
        real_file_dir.join("gamma.csv"),
        root.join("data-backups").join("x.csv"),
    ] {
        assert!(!inside(&p), "outside: {}", p.display());
    }
    // The live wallet file by the link's name counts too (whichever chain
    // runs: the helper takes none since P6-X84).
    assert!(inside(
        &data.join("regtest").join("wallets").join("alpha.sqlite")
    ));
    // A wallets folder that can't be listed refuses (fail closed).
    let locked = root.join("locked");
    std::fs::create_dir_all(locked.join("regtest").join("wallets")).unwrap();
    let w = locked.join("regtest").join("wallets");
    std::fs::set_permissions(&w, Permissions::from_mode(0o300)).unwrap();
    let listable = std::fs::read_dir(&w).is_ok(); // root reads anyway
    assert_eq!(
        super::in_data_folder(&disk.join("x.csv"), &locked),
        !listable,
        "an unlistable wallets folder refuses"
    );
    std::fs::set_permissions(&w, Permissions::from_mode(0o700)).unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

/// P6-X51b (X51-R C1): every chain's folders count, not only the running
/// network's. Regtest runs; the mainnet chain folder is a link to another
/// disk, and one mainnet wallet file there is itself a link. The live
/// file, a new name and the chain folder at the real place, the live file
/// by the link's name, and the linked file's real path and its sidecar
/// all refuse, whichever chain runs (the helper takes none since P6-X84);
/// a folder beside the disk is fine. A stray
/// file named `main` holds no chain and blocks nothing beside it. Red:
/// the running network's folders only (`Chain::ALL` back to
/// `[network]`): every mainnet target answers `false` on regtest; the
/// stray `main` refuses everything with `resolve` stopping at a file.
#[cfg(unix)]
#[test]
fn in_data_folder_counts_the_other_chains_linked_folders() {
    use std::os::unix::fs::symlink;
    let root = fresh_dir("x51b-chains");
    let (data, disk, files) = (root.join("data"), root.join("disk"), root.join("files"));
    let real_wallets = disk.join("main").join("wallets");
    for d in [&data, &real_wallets, &files] {
        std::fs::create_dir_all(d).unwrap();
    }
    symlink(disk.join("main"), data.join("main")).unwrap();
    std::fs::write(real_wallets.join("mainw.sqlite"), b"db").unwrap();
    let linked = files.join("w2.sqlite");
    std::fs::write(&linked, b"db").unwrap();
    symlink(&linked, real_wallets.join("w2.sqlite")).unwrap();
    for p in [
        real_wallets.join("mainw.sqlite"),
        real_wallets.join("copy.sqlite"),
        disk.join("main").join("x.csv"),
        data.join("main").join("wallets").join("mainw.sqlite"),
        linked.clone(),
        files.join("w2.sqlite-wal"),
    ] {
        assert!(super::in_data_folder(&p, &data), "inside: {}", p.display());
    }
    for p in [disk.join("x.csv"), files.join("w3.csv")] {
        assert!(
            !super::in_data_folder(&p, &data),
            "outside: {}",
            p.display()
        );
    }
    let stray = root.join("stray");
    std::fs::create_dir_all(stray.join("regtest").join("wallets")).unwrap();
    std::fs::write(stray.join("main"), b"not a folder").unwrap();
    assert!(
        !super::in_data_folder(&disk.join("x.csv"), &stray),
        "a stray file named main blocks nothing"
    );
    assert!(
        super::in_data_folder(&stray.join("main"), &stray),
        "the stray file itself is inside"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// P6-X51b (X51-R C2): a target that is itself a link in the data folder
/// or in a (linked) chain folder, pointing outside, counts where it
/// lands: the final rename replaces the link there (`gui.toml` would
/// become a CSV). By the link's name or by the chain folder's real place,
/// both refuse; the place a link points to is fine on its own. Red: only
/// the fully resolved target compared (no landing path): all three links
/// answer `false`.
#[cfg(unix)]
#[test]
fn a_target_that_is_itself_a_link_counts_where_it_lands() {
    use std::os::unix::fs::symlink;
    let root = fresh_dir("x51b-landing");
    let (data, disk, out) = (root.join("data"), root.join("disk"), root.join("out"));
    let real_chain = disk.join("regtest");
    for d in [&data, &real_chain.join("wallets"), &out] {
        std::fs::create_dir_all(d).unwrap();
    }
    symlink(&real_chain, data.join("regtest")).unwrap();
    std::fs::write(out.join("gui.toml"), b"[gui]").unwrap();
    symlink(out.join("gui.toml"), data.join("gui.toml")).unwrap();
    // A dangling one in the chain folder: followed by hand, still outside.
    symlink(out.join("peers.dat"), real_chain.join("peers.dat")).unwrap();
    for p in [
        data.join("gui.toml"),
        data.join("regtest").join("peers.dat"),
        real_chain.join("peers.dat"),
    ] {
        assert!(super::in_data_folder(&p, &data), "inside: {}", p.display());
    }
    for p in [out.join("gui.toml"), out.join("peers.dat")] {
        assert!(
            !super::in_data_folder(&p, &data),
            "outside: {}",
            p.display()
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// P6-X51b (X51-R C3): an entry of the wallets folder that can't be
/// resolved (a two-link loop) blocks nothing unless it is named like a
/// wallet file or its sidecar (Core counts it: fail closed). A `wallets`
/// that is a file holds no wallet and blocks nothing. Red: the X51 rule
/// (any unresolvable entry, or a wallets folder that can't be listed for
/// any reason, refuses): `/out/x.rlbackup` refuses beside `junk`.
#[cfg(unix)]
#[test]
fn one_broken_entry_in_the_wallets_folder_blocks_only_by_a_wallet_name() {
    use std::os::unix::fs::symlink;
    let root = fresh_dir("x51b-broken");
    let (data, out) = (root.join("data"), root.join("out"));
    let wallets = data.join("regtest").join("wallets");
    std::fs::create_dir_all(&wallets).unwrap();
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(wallets.join("alpha.sqlite"), b"db").unwrap();
    symlink(wallets.join("junk2"), wallets.join("junk")).unwrap();
    symlink(wallets.join("junk"), wallets.join("junk2")).unwrap();
    let target = out.join("x.rlbackup");
    let inside = |d: &Path| super::in_data_folder(&target, d);
    assert!(!inside(&data), "a loop named junk blocks nothing");
    for name in ["beta.sqlite", "beta.sqlite-wal", "Beta.SQLITE-journal"] {
        let (a, b) = (wallets.join(name), wallets.join("loop"));
        symlink(&b, &a).unwrap();
        symlink(&a, &b).unwrap();
        assert!(inside(&data), "a loop named {name} refuses");
        std::fs::remove_file(&a).unwrap();
        std::fs::remove_file(&b).unwrap();
    }
    assert!(!inside(&data), "junk alone again");
    let stray = root.join("stray");
    std::fs::create_dir_all(stray.join("regtest")).unwrap();
    std::fs::write(stray.join("regtest").join("wallets"), b"not a folder").unwrap();
    assert!(!inside(&stray), "a file named wallets blocks nothing");
    let _ = std::fs::remove_dir_all(&root);
}

/// P6-X51b (X51-R C4): beside a linked wallet file's real place only the
/// file and its three sidecars count; a new name that starts with the
/// file's (`alpha.sqlite.rlbackup`, `alpha.sqlite-2025.csv`) is a new
/// file and fine. Red: the X51 prefix match: those refuse.
#[cfg(unix)]
#[test]
fn only_the_three_sidecars_beside_a_linked_wallet_file_count() {
    let root = fresh_dir("x51b-sidecars");
    let (data, files) = (root.join("data"), root.join("files"));
    let wallets = data.join("regtest").join("wallets");
    std::fs::create_dir_all(&wallets).unwrap();
    std::fs::create_dir_all(&files).unwrap();
    let real = files.join("alpha.sqlite");
    std::fs::write(&real, b"db").unwrap();
    std::os::unix::fs::symlink(&real, wallets.join("alpha.sqlite")).unwrap();
    let inside = |n: &str| super::in_data_folder(&files.join(n), &data);
    for n in [
        "alpha.sqlite",
        "alpha.sqlite-wal",
        "alpha.sqlite-shm",
        "alpha.sqlite-journal",
    ] {
        assert!(inside(n), "inside: {n}");
    }
    for n in [
        "alpha.sqlite.rlbackup",
        "alpha.sqlite-2025.csv",
        "alpha.sqlite-walx",
        "alpha-2026-11-26.rlbackup",
    ] {
        assert!(!inside(n), "outside: {n}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// P6-X51: the sidecar rule on Windows paths, checked on any host: same
/// folder without case or `\\?\`, the file's name plus `-wal`, `-shm` or
/// `-journal` and nothing else (P6-X51b, X51-R C4).
#[test]
fn a_linked_wallet_files_sidecars_compare_without_case() {
    use super::is_sidecar;
    let file = Path::new(r"\\?\D:\Moved\Alpha.sqlite");
    for t in [
        r"d:\moved\alpha.SQLITE-wal",
        r"D:\Moved\Alpha.sqlite-Shm",
        r"d:/moved/alpha.sqlite-JOURNAL",
    ] {
        assert!(is_sidecar(Path::new(t), file, true), "{t}");
    }
    for t in [
        r"d:\moved\alpha.sqlite.rlbackup",
        r"d:\moved\alpha.sqlite-2025.csv",
        r"d:\moved\alpha.sqlite-walx",
    ] {
        assert!(!is_sidecar(Path::new(t), file, true), "{t}");
    }
    assert!(!is_sidecar(
        Path::new(r"d:\moved\beta.sqlite-wal"),
        file,
        true
    ));
    assert!(!is_sidecar(
        Path::new(r"d:\other\alpha.sqlite-wal"),
        file,
        true
    ));
    let unix = Path::new("/moved/alpha.sqlite");
    for t in ["/moved/alpha.sqlite-shm", "/moved/alpha.sqlite-journal"] {
        assert!(is_sidecar(Path::new(t), unix, false), "{t}");
    }
    for t in [
        "/moved/Alpha.sqlite-shm",
        "/moved/alpha.sqlite-WAL",
        "/moved/alpha.sqlite.rlbackup",
        "/moved/alpha.sqlite-2025.csv",
    ] {
        assert!(!is_sidecar(Path::new(t), unix, false), "{t}");
    }
    assert!(!is_sidecar(
        Path::new("/moved/sub/alpha.sqlite-shm"),
        unix,
        false
    ));
}

/// P6-X84 (X51b-R C1): a root that isn't there (the drive of a junctioned
/// chain folder, unplugged) stands as given, so the folders on it still
/// compare by name and a target elsewhere is fine. Simulated with every
/// root gone on this thread (`test_seam::unplug`; on Linux every path
/// shares `/`, a Windows drive root can't vanish here). Red: `resolve`
/// answers `None` at the root (it has no file name), and every target
/// counts as inside.
#[cfg(unix)]
#[test]
fn a_missing_drive_root_resolves_as_given() {
    let gone = PathBuf::from(format!("/rl-x84-gone-{}", std::process::id()));
    let data = gone.join("data");
    test_seam::unplug(Some(PathBuf::from("/")));
    let root = super::resolve(Path::new("/"), 0);
    let main = super::resolve(&data.join("main"), 0);
    let elsewhere = super::in_data_folder(&gone.join("out").join("x.csv"), &data);
    let on_it = [
        data.join("main").join("wallets").join("w.sqlite"),
        data.join("regtest").join("x.csv"),
        data.join("x.csv"),
    ]
    .map(|p| super::in_data_folder(&p, &data));
    test_seam::unplug(None);
    assert_eq!(root.as_deref(), Some(Path::new("/")), "the root as given");
    assert_eq!(main, Some(data.join("main")));
    assert!(!elsewhere, "a target in another folder is fine");
    assert_eq!(on_it, [true; 3], "the folders on the missing drive count");
}

/// P6-X84 (X51b-R C2): on a case-insensitive volume (exFAT or FAT under
/// Linux, macOS by default) a differently cased name for a linked chain
/// or wallets folder, a linked wallet file or its sidecar is the same
/// place: compared by file identity it counts, though not by name. The
/// volume is simulated by looking identities up without case under the
/// test's folder (`test_seam::fold_case_under`). On the real
/// case-sensitive volume the same names are other places and fine, except
/// a sidecar name in another case beside the real file (the stricter
/// reading). Red: names only (`file_id` answering `None`): every
/// differently cased target answers `false`.
#[cfg(unix)]
#[test]
fn a_case_insensitive_volume_compares_by_file_identity() {
    use std::os::unix::fs::symlink;
    let root = fresh_dir("x84-case");
    let (data, disk, files) = (root.join("data"), root.join("disk"), root.join("files"));
    let real_wallets = disk.join("regtest").join("wallets");
    for d in [&data, &real_wallets, &files] {
        std::fs::create_dir_all(d).unwrap();
    }
    symlink(disk.join("regtest"), data.join("regtest")).unwrap();
    std::fs::write(real_wallets.join("alpha.sqlite"), b"db").unwrap();
    let beta = files.join("beta.sqlite");
    std::fs::write(&beta, b"db").unwrap();
    symlink(&beta, real_wallets.join("beta.sqlite")).unwrap();
    let inside = |p: &PathBuf| super::in_data_folder(p, &data);
    let other_case = [
        disk.join("REGTEST").join("x.csv"),
        disk.join("Regtest").join("Wallets").join("alpha.sqlite"),
        disk.join("REGTEST").join("not-yet").join("x.csv"),
        root.join("FILES").join("BETA.sqlite"),
        files.join("BETA.SQLITE-WAL"),
        root.join("Files").join("beta.sqlite-Journal"),
    ];
    let fine = [
        disk.join("x.csv"),
        root.join("FILES").join("gamma.csv"),
        files.join("BETA.sqlite.rlbackup"),
        root.join("DISK").join("other").join("x.csv"),
    ];
    test_seam::fold_case_under(Some(root.clone()));
    let folded = other_case.each_ref().map(inside);
    let folded_fine = fine.each_ref().map(inside);
    test_seam::fold_case_under(None);
    for (p, v) in other_case.iter().zip(folded) {
        assert!(v, "case-insensitive: inside: {}", p.display());
    }
    for (p, v) in fine.iter().zip(folded_fine) {
        assert!(!v, "case-insensitive: outside: {}", p.display());
    }
    for p in other_case.iter().chain(&fine) {
        assert!(!inside(p), "case-sensitive: outside: {}", p.display());
    }
    assert!(
        inside(&files.join("beta.sqlite-WAL")),
        "a sidecar name in another case beside the real file"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// P6-X84 (delta a1/a5 T7, the backup twin of the CSV fallback): on a
/// file system without hard links the backup claims its name before the
/// rename, so a file that appears there once the fallback starts is kept:
/// `BackupFileExists`, its bytes as they were, no temporary file left.
/// With nothing there the backup is placed, owner-only, and no claim
/// stays beside it; a rename that fails takes its claim away. Red (the
/// X29 fallback: check, then rename, the file appearing between): the
/// late file is replaced and the call answers `Ok`.
#[test]
fn without_hard_links_a_file_that_appears_at_the_target_is_kept() {
    use std::io::Write as _;
    let out = fresh_dir("x84-nolinks");
    let no_links =
        |_: &Path, _: &Path| -> std::io::Result<()> { Err(std::io::ErrorKind::Unsupported.into()) };
    let temp = |bytes: &[u8]| {
        let (t, mut f) = super::Leftover::create(&out, super::TEMP_PREFIX).unwrap();
        f.write_all(bytes).unwrap();
        t
    };
    let dest = out.join("alpha.rlbackup");
    let err = super::place_new_with(temp(b"ours"), &dest, no_links, || {
        std::fs::write(&dest, test_seam::LATE_FILE).unwrap();
    })
    .unwrap_err();
    assert_eq!(err, CoreError::BackupFileExists);
    assert_eq!(
        std::fs::read(&dest).unwrap(),
        test_seam::LATE_FILE,
        "the late file was replaced"
    );
    assert_eq!(entries(&out), vec!["alpha.rlbackup"], "a temporary file");

    let free = out.join("beta.rlbackup");
    super::place_new_with(temp(b"ours"), &free, no_links, || {}).unwrap();
    assert_eq!(std::fs::read(&free).unwrap(), b"ours");
    assert_owner_only(&free);
    assert_eq!(entries(&out), vec!["alpha.rlbackup", "beta.rlbackup"]);

    let lost = temp(b"ours");
    std::fs::remove_file(lost.path()).unwrap();
    let err =
        super::place_new_with(lost, &out.join("gamma.rlbackup"), no_links, || {}).unwrap_err();
    assert!(matches!(err, CoreError::Io(_)), "{err:?}");
    assert_eq!(
        entries(&out),
        vec!["alpha.rlbackup", "beta.rlbackup"],
        "the claim stayed"
    );
    let _ = std::fs::remove_dir_all(&out);
}

// ---------------------------------------------------------------------------
// restore_backup refusals

/// A damaged file — one payload byte, the magic, the length, the MAC, a
/// missing last byte — is `BackupDamaged`, refused before anything is
/// written (the restore's scratch copy lives in `wallets/`, so an empty
/// folder also shows the image was never handed to SQLite).
#[tokio::test]
async fn a_damaged_backup_is_refused_before_any_write() {
    let _g = guard().await;
    let (out, dest) = backup_of("tamper", "alpha", WORDS).await;
    let good = std::fs::read(&dest).unwrap();
    let flip = |at: usize| {
        let mut b = good.clone();
        b[at] ^= 0x01;
        b
    };
    let cases = [
        ("a payload byte", flip(rl_store::backup::HEADER_LEN + 4_000)),
        ("the magic", flip(0)),
        ("the payload length", flip(rl_store::backup::HEADER_LEN - 8)),
        ("the first payload byte", flip(rl_store::backup::HEADER_LEN)),
        ("the MAC", flip(good.len() - 1)),
        ("the MAC's first byte", flip(good.len() - 32)),
        ("the last byte cut", good[..good.len() - 1].to_vec()),
    ];

    let dir2 = fresh_dir("tamper-dst");
    let core = Core::start(cfg(&dir2)).unwrap();
    let bad = out.join("bad.rlbackup");
    for (what, bytes) in cases {
        std::fs::write(&bad, &bytes).unwrap();
        assert_eq!(
            core.restore_backup(bad.clone(), "beta".into(), pw())
                .await
                .unwrap_err(),
            CoreError::BackupDamaged,
            "{what}"
        );
        assert!(
            entries(&wallets_dir(&dir2)).is_empty(),
            "{what}: something was written"
        );
        assert_sqlite_never_saw_it(what);
        assert!(!core.lock_status().exists, "{what}");
    }
    done(core, &[&dir2, &out]).await;
}

/// A wrong password is `WrongPassword` and leaves no wallet behind; the
/// right one then restores the same file.
#[tokio::test]
async fn a_wrong_password_leaves_no_wallet_behind() {
    let _g = guard().await;
    let (out, dest) = backup_of("wrongpw", "alpha", WORDS).await;
    let dir2 = fresh_dir("wrongpw-dst");
    let core = Core::start(cfg(&dir2)).unwrap();
    assert_eq!(
        core.restore_backup(dest.clone(), "beta".into(), wrong_pw())
            .await
            .unwrap_err(),
        CoreError::WrongPassword
    );
    assert!(entries(&wallets_dir(&dir2)).is_empty());
    assert_sqlite_never_saw_it("a wrong password");
    assert!(!core.lock_status().exists);

    core.restore_backup(dest.clone(), "beta".into(), pw())
        .await
        .unwrap();
    assert_eq!(wallet_files(&dir2), vec!["beta.sqlite"]);
    done(core, &[&dir2, &out]).await;
}

/// On a computer that has the wallet: the same backup again is
/// `WalletAlreadyHere` (under a new name or the same one); another
/// wallet's backup under the taken name is refused for the name, and
/// under a free name by the one-wallet rule. A watch-only wallet backs up
/// like any other (its file holds no key).
#[tokio::test]
async fn the_same_wallet_twice_and_a_taken_name_are_refused() {
    let _g = guard().await;
    let (out_a, a) = backup_of("twice-a", "alpha", WORDS).await;

    // A watch-only wallet from another seed's xpub, backed up.
    let other_xpub = Keychain::from_mnemonic(
        &Mnemonic::from_words(OTHER_WORDS).unwrap(),
        "",
        &Params::REGTEST,
    )
    .unwrap()
    .xpub_for_account(0)
    .unwrap()
    .to_string();
    let dir_w = fresh_dir("twice-w");
    let core = Core::start(cfg(&dir_w)).unwrap();
    core.restore_wallet(RestoreWallet {
        name: "watch".into(),
        password: pw(),
        source: RestoreSource::Xpub(other_xpub),
        birthday: None,
    })
    .await
    .unwrap();
    let out_w = fresh_dir("twice-w-out");
    let w = out_w.join("watch.rlbackup");
    core.backup_wallet(w.clone(), pw(), None).await.unwrap();
    assert!(w.is_file(), "a watch-only wallet can be backed up");
    done(core, &[&dir_w]).await;

    let dir2 = fresh_dir("twice-dst");
    let core = Core::start(cfg(&dir2)).unwrap();
    core.restore_backup(a.clone(), "beta".into(), pw())
        .await
        .unwrap();
    for name in ["gamma", "beta"] {
        let err = core
            .restore_backup(a.clone(), name.into(), pw())
            .await
            .unwrap_err();
        assert_eq!(err, CoreError::WalletAlreadyHere, "{name}");
        assert_eq!(err.to_string(), "This wallet is already on this computer.");
    }
    assert_eq!(
        core.restore_backup(w.clone(), "beta".into(), pw())
            .await
            .unwrap_err(),
        CoreError::Other("A wallet with this name already exists.".into())
    );
    assert!(matches!(
        core.restore_backup(w.clone(), "delta".into(), pw())
            .await
            .unwrap_err(),
        CoreError::Other(m) if m.contains("a wallet already exists")
    ));
    assert_eq!(wallet_files(&dir2), vec!["beta.sqlite"]);
    done(core, &[&dir2, &out_a, &out_w]).await;
}

/// A backup from a newer app version is refused cleanly, never half
/// opened: a newer wallet schema, and a newer envelope format.
#[tokio::test]
async fn a_backup_from_a_newer_version_is_refused() {
    let _g = guard().await;
    let (out, dest) = backup_of("newer", "alpha", WORDS).await;
    let good = std::fs::read(&dest).unwrap();

    // A newer schema: one more `schema_version` row in the database image,
    // wrapped in a valid envelope.
    let db_file = out.join("image.sqlite");
    std::fs::write(
        &db_file,
        rl_store::backup::decode(&good, PASSWORD.as_bytes()).unwrap(),
    )
    .unwrap();
    {
        let conn = rusqlite::Connection::open(&db_file).unwrap();
        conn.execute(
            "INSERT INTO schema_version (version, description) VALUES (9999, 'from the future')",
            [],
        )
        .unwrap();
    }
    let newer_schema = out.join("newer-schema.rlbackup");
    std::fs::write(
        &newer_schema,
        rl_store::backup::encode(&std::fs::read(&db_file).unwrap(), PASSWORD.as_bytes()).unwrap(),
    )
    .unwrap();

    // A newer envelope format (the version field is read before the MAC:
    // this build cannot know a newer layout).
    let mut bytes = good.clone();
    bytes[8..12].copy_from_slice(&3u32.to_le_bytes());
    let newer_format = out.join("newer-format.rlbackup");
    std::fs::write(&newer_format, &bytes).unwrap();

    let dir2 = fresh_dir("newer-dst");
    let core = Core::start(cfg(&dir2)).unwrap();
    for file in [newer_schema, newer_format] {
        assert_eq!(
            core.restore_backup(file.clone(), "beta".into(), pw())
                .await
                .unwrap_err(),
            CoreError::BackupTooNew,
            "{}",
            file.display()
        );
        assert!(entries(&wallets_dir(&dir2)).is_empty());
        assert!(!core.lock_status().exists);
    }
    done(core, &[&dir2, &out]).await;
}

// ---------------------------------------------------------------------------
// P6-X02 (closing-review finding 201): the file is authenticated with the
// password before anything in it is used

/// Nothing of a refused restore is left: no wallet, no scratch file.
fn assert_nothing_restored(core: &Core, dir: &Path, what: &str) {
    assert!(
        entries(&wallets_dir(dir)).is_empty(),
        "{what}: something was written"
    );
    assert_sqlite_never_saw_it(what);
    assert!(!core.lock_status().exists, "{what}");
}

/// The finding's attack: someone who can write the backup file, but does
/// not know the password, changes a contact in the database image. Every
/// way to wrap the edited image again is refused before any write: the
/// real header and MAC around it (`BackupDamaged`), a new envelope under
/// another password (`WrongPassword`), and the old version 1 envelope
/// with a matching SHA-256 (`BackupOldFormat`), which restored cleanly
/// before this card. The untouched file still restores.
#[tokio::test]
async fn an_edited_backup_is_refused_however_it_is_wrapped_again() {
    use bitcoin::hashes::{Hash, sha256};
    let _g = guard().await;
    let (out, dest) = backup_of("edited", "alpha", WORDS).await;
    let good = std::fs::read(&dest).unwrap();
    let header = rl_store::backup::HEADER_LEN;

    // The edited image: one more contact.
    let db_file = out.join("image.sqlite");
    std::fs::write(
        &db_file,
        rl_store::backup::decode(&good, PASSWORD.as_bytes()).unwrap(),
    )
    .unwrap();
    {
        let conn = rusqlite::Connection::open(&db_file).unwrap();
        conn.execute(
            "INSERT INTO address_book (address, label) VALUES ('yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe', 'Alice')",
            [],
        )
        .unwrap();
    }
    let edited = std::fs::read(&db_file).unwrap();
    assert_ne!(edited, good[header..good.len() - 32]);

    // 1. The real header (salt, password check) and the real MAC, with the
    //    length field set for the new image.
    let mut spliced = good[..header - 8].to_vec();
    spliced.extend_from_slice(&(edited.len() as u64).to_le_bytes());
    spliced.extend_from_slice(&edited);
    spliced.extend_from_slice(&good[good.len() - 32..]);
    // 2. A fresh envelope under a password the attacker picked.
    let resealed = rl_store::backup::encode(&edited, b"the-attackers-own-1!").unwrap();
    // 3. The unauthenticated version 1 envelope, its checksum recomputed.
    let mut v1 = Vec::new();
    v1.extend_from_slice(rl_store::backup::MAGIC);
    v1.extend_from_slice(&1_u32.to_le_bytes());
    v1.extend_from_slice(&(edited.len() as u64).to_le_bytes());
    v1.extend_from_slice(&edited);
    v1.extend_from_slice(&sha256::Hash::hash(&edited).to_byte_array());

    let dir2 = fresh_dir("edited-dst");
    let core = Core::start(cfg(&dir2)).unwrap();
    let bad = out.join("bad.rlbackup");
    for (what, bytes, want) in [
        ("spliced", spliced, CoreError::BackupDamaged),
        ("resealed", resealed, CoreError::WrongPassword),
        ("version 1", v1, CoreError::BackupOldFormat),
    ] {
        std::fs::write(&bad, &bytes).unwrap();
        let err = core
            .restore_backup(bad.clone(), "beta".into(), pw())
            .await
            .unwrap_err();
        assert_eq!(err, want, "{what}");
        assert_nothing_restored(&core, &dir2, what);
    }
    let text = CoreError::BackupOldFormat.to_string();
    assert!(text.contains("make a new backup"), "{text}");

    core.restore_backup(dest.clone(), "beta".into(), pw())
        .await
        .unwrap();
    assert!(core.address_book().await.is_empty(), "no contact came in");
    done(core, &[&dir2, &out]).await;
}

/// A change inside the header fields before the payload length (the KDF
/// cost, the salt, the password check) is refused before any write too;
/// it reads as a wrong password, or as damage when the cost is out of
/// bounds.
#[tokio::test]
async fn a_changed_header_is_refused_before_any_write() {
    let _g = guard().await;
    let (out, dest) = backup_of("header", "alpha", WORDS).await;
    let good = std::fs::read(&dest).unwrap();
    let dir2 = fresh_dir("header-dst");
    let core = Core::start(cfg(&dir2)).unwrap();
    let bad = out.join("bad.rlbackup");
    for (what, at, bit, want) in [
        ("the KDF memory cost", 12, 0x01, CoreError::WrongPassword),
        (
            "a KDF cost out of bounds",
            15,
            0x80,
            CoreError::BackupDamaged,
        ),
        ("the salt", 24, 0x01, CoreError::WrongPassword),
        ("the password check", 71, 0x80, CoreError::WrongPassword),
    ] {
        let mut bytes = good.clone();
        bytes[at] ^= bit;
        std::fs::write(&bad, &bytes).unwrap();
        assert_eq!(
            core.restore_backup(bad.clone(), "beta".into(), pw())
                .await
                .unwrap_err(),
            want,
            "{what}"
        );
        assert_nothing_restored(&core, &dir2, what);
    }
    done(core, &[&dir2, &out]).await;
}

/// The picked file is read bounded: a folder is an I/O error that names
/// no path, and a file over the size cap is `BackupDamaged` at once,
/// unread.
#[tokio::test]
async fn a_folder_or_a_huge_file_is_refused_unread() {
    let _g = guard().await;
    let out = fresh_dir("bounded-out");
    let dir2 = fresh_dir("bounded-dst");
    let core = Core::start(cfg(&dir2)).unwrap();

    let err = core
        .restore_backup(out.clone(), "beta".into(), pw())
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::Io(_)), "{err:?}");
    assert!(!err.to_string().contains(&*out.to_string_lossy()), "{err}");
    assert_nothing_restored(&core, &dir2, "a folder");

    #[cfg(unix)]
    {
        let big = out.join("huge.rlbackup");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(rl_store::backup::MAX_FILE_LEN + 1).unwrap();
        drop(f);
        let started = std::time::Instant::now();
        assert_eq!(
            core.restore_backup(big, "beta".into(), pw())
                .await
                .unwrap_err(),
            CoreError::BackupDamaged
        );
        assert!(started.elapsed().as_secs() < 5, "the file was read");
        assert_nothing_restored(&core, &dir2, "a huge file");
    }
    done(core, &[&dir2, &out]).await;
}
