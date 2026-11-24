//! P6-V04 (finding 012): one process per data folder. `Core::start` takes an
//! exclusive OS lock on `<data>/<network>/.lock`; a second process on the same
//! folder gets `CoreError::AlreadyRunning`, and the lock goes when the first
//! Core shuts down (or its process dies).
//!
//! The Core slot is process-wide, so "a second Core" is a second PROCESS: the
//! test re-runs this test binary as a child that runs only
//! [`single_instance_child_probe`] with the data dir in an env var, and reads
//! the child's one result line. Without the env var the probe is a no-op.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};
use std::process::Command;

use rl_core::Chain;
use rl_core::api::{Core, CoreConfig, CoreError};
use rl_core::data_dir::DataDirLock;

/// The child probe's data dir (unset: the probe does nothing).
const CHILD_DIR_VAR: &str = "RL_V04_CHILD_DATA_DIR";
/// The prefix of the child's one result line.
const CHILD_LINE: &str = "V04-CHILD: ";

fn fresh_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!(
        "rl-v04-single-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn regtest_cfg(data_dir: &Path) -> CoreConfig {
    CoreConfig {
        data_dir: data_dir.to_path_buf(),
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: vec![],
        paranoid: false,
    }
}

fn shutdown(core: Core) {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(core.shutdown());
}

/// Run the child probe on `dir` in a fresh process; its result word.
fn probe_in_child(dir: &Path) -> String {
    let exe = std::env::current_exe().expect("the test binary path");
    let out = Command::new(exe)
        .args([
            "--exact",
            "single_instance::single_instance_child_probe",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_DIR_VAR, dir)
        .output()
        .expect("the child test process runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .find_map(|l| {
            l.find(CHILD_LINE)
                .map(|i| l[i + CHILD_LINE.len()..].trim().to_string())
        })
        .unwrap_or_else(|| {
            panic!(
                "the child printed no result line (status {:?}); stdout:\n{stdout}\nstderr:\n{}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            )
        })
}

/// The child half: start a Core on the dir from the env var and print what
/// happened. A no-op in the normal run (no env var).
#[test]
fn single_instance_child_probe() {
    let Some(dir) = std::env::var_os(CHILD_DIR_VAR) else {
        return;
    };
    let dir = PathBuf::from(dir);
    match Core::start(regtest_cfg(&dir)) {
        Ok(core) => {
            println!("{CHILD_LINE}started");
            shutdown(core);
        }
        Err(CoreError::AlreadyRunning) => println!("{CHILD_LINE}already-running"),
        Err(e) => println!("{CHILD_LINE}error {e}"),
    }
}

/// Acceptance (finding 012): a second Core (another process) on the same
/// data dir is refused with `AlreadyRunning`; once the first shuts down, a
/// start works again — and the `.lock` file left behind blocks nothing.
#[test]
fn second_core_on_the_same_dir_is_already_running() {
    let dir = fresh_dir("second");
    let core = Core::start(regtest_cfg(&dir)).expect("the first Core starts");
    assert_eq!(
        probe_in_child(&dir),
        "already-running",
        "a second process on the same data dir must be refused"
    );
    shutdown(core);
    let lock = DataDirLock::path(&dir, Chain::Regtest);
    assert!(lock.is_file(), "the lock file stays behind after shutdown");
    assert_eq!(
        probe_in_child(&dir),
        "started",
        "after the first Core shut down, a start works again (the stale file blocks nothing)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The same lock seen from the other side: a lock another holder keeps (the
/// GUI's, as `rl-cli` meets it) refuses this process's `Core::start` with
/// `AlreadyRunning`, opens no wallet, and writes no secret into the lock file;
/// dropping the holder lets the start through.
#[test]
fn a_held_lock_refuses_core_start_until_dropped() {
    let dir = fresh_dir("held");
    let held = DataDirLock::acquire(&dir, Chain::Regtest).expect("take the lock");
    match Core::start(regtest_cfg(&dir)) {
        Err(CoreError::AlreadyRunning) => {}
        Ok(core) => {
            shutdown(core);
            panic!("Core::start went through a held lock");
        }
        Err(e) => panic!("want AlreadyRunning, got {e:?}"),
    }
    drop(held);
    let core = Core::start(regtest_cfg(&dir)).expect("starts once the holder dropped the lock");
    // While this Core runs, the lock is taken: a second holder is refused.
    assert!(matches!(
        DataDirLock::acquire(&dir, Chain::Regtest),
        Err(CoreError::AlreadyRunning)
    ));
    shutdown(core);
    // Shutdown released it.
    drop(DataDirLock::acquire(&dir, Chain::Regtest).expect("free after shutdown"));
    // The lock file holds nothing (no secret, never read).
    let len = std::fs::metadata(DataDirLock::path(&dir, Chain::Regtest))
        .expect("the lock file")
        .len();
    assert_eq!(len, 0, "the lock file is empty");
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-V04-F1 (finding 012 item 4): while a Core holds the folder (the GUI or
/// `sync --follow`), a `ReadOnlyWallet` still opens it — without the lock —
/// reads what the Core committed, and leaves the wallet file unchanged. A
/// folder with no wallet reads empty and gains no file.
#[test]
fn read_only_wallet_reads_beside_a_running_core() {
    use rl_core::api::{CreateWallet, HistoryQuery, SecretString};
    use rl_core::read_only::ReadOnlyWallet;

    let dir = fresh_dir("ro");
    let core = Core::start(regtest_cfg(&dir)).expect("the writer Core starts");
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(core.create_wallet(CreateWallet {
            name: "w".into(),
            // A password the P6-V09 rule accepts (12+ characters).
            password: SecretString::new("Rv8#nTq3!wLs".to_string()),
            passphrase: None,
        }))
        .expect("create_wallet");
    // The writer's own reads come first: its ledger handle may checkpoint
    // the WAL (P6-G01), which is the writer's write, not the reader's.
    let core_balances = core.snapshot().balances;
    let wallet = dir.join("regtest").join("wallets").join("w.sqlite");
    let before = std::fs::read(&wallet).expect("wallet bytes");

    let ro = ReadOnlyWallet::open(&dir, Chain::Regtest).expect("opens beside the running Core");
    assert!(
        ro.history(&HistoryQuery::default())
            .expect("history")
            .is_empty()
    );
    assert_eq!(ro.snapshot().balances, core_balances);
    assert!(ro.assets().expect("assets").is_empty());
    assert!(ro.futures().expect("futures").is_empty());
    drop(ro);
    assert_eq!(
        std::fs::read(&wallet).expect("wallet bytes"),
        before,
        "a read-only reader writes nothing into the wallet file"
    );
    // The lock is still the Core's: the reader never took it.
    assert!(matches!(
        DataDirLock::acquire(&dir, Chain::Regtest),
        Err(CoreError::AlreadyRunning)
    ));
    shutdown(core);

    let empty = fresh_dir("ro-empty");
    let ro = ReadOnlyWallet::open(&empty, Chain::Regtest).expect("no wallet reads empty");
    assert!(
        ro.history(&HistoryQuery::default())
            .expect("history")
            .is_empty()
    );
    drop(ro);
    assert!(
        std::fs::read_dir(&empty).unwrap().next().is_none(),
        "a read-only reader creates no folder or file"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&empty);
}
