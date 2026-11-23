//! P5-FX-004c: a wallet created DURING the startup sequence must be
//! scanned and credited.
//!
//! The cancel-lane regression (11-14): 020c's per-pass header Sync
//! reporting (`SyncPhase::Headers` now carries the real height, not 0)
//! lets a GUI bootstrap create its wallet while the Core's startup
//! sequence is still running — after the header pass, before the scan
//! phase. A runtime built with no wallet (`ensure_spv` captured
//! `ledger` / `wallet_db` as `None`) then adopts that wallet's watch set
//! in its scan phase, so the first pump round no longer looks
//! wallet-less and never attaches it: delivered events are dropped (no
//! ledger) and the resume point never persists (`scanned_height` absent
//! → `LiveSide::pump` step 2 refuses to scan past the startup tip). The
//! funded block is never booked — rl-gui's
//! `bootstrap_live_home_rows_and_price_off` times out at "the funded row
//! is booked". The process-wide stop/pause slots are NOT involved (the
//! failing run's flags were clean; 004a alone passes this exact test).
//!
//! This is that repro at the rl-core level: Core #1 syncs without a
//! wallet; the wallet is created mid-sequence (right after the header
//! pass reports a height — the GUI's env-warm signal), funded from the
//! faucet, mined; the funded coin must be credited within a bound. Red
//! before the fix (the attach moved into the startup scan phase), green
//! after.
//!
//! Owns a fresh harness (down + up, down on every exit — the
//! `restart_regtest.rs` shape) and serializes behind the process-wide
//! Core slot like every other live test here.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use rl_core::api::{Core, CoreConfig, CreateWallet, SecretString, SyncPhase};
use rl_core::driver::LiveDriver;
use rl_core::{Address, Chain, Params};
use serde_json::Value;

/// Serializes every test here: one `Core` runtime per process.
static LIVE_LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();

fn lock() -> std::sync::MutexGuard<'static, ()> {
    LIVE_LOCK
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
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

fn fresh_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!("rl-midseq-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A regtest `CoreConfig` on a fresh data dir.
fn cfg(data_dir: &Path) -> CoreConfig {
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

/// Brings the harness down on every exit from the live test (the
/// `restart_regtest.rs` shape): the test restarts the env, so it must not
/// leave a fresh env running for sibling cards.
struct HarnessDown;

impl Drop for HarnessDown {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                xtask_regtest("down", &[])
            }))
            .is_ok();
            eprintln!(
                "midseq e2e panicked; regtest down {} (env left as found)",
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

/// Drive one `Core` async `fn` on the test's own small multi-thread
/// runtime (the CLI/CoreHandle shape — the driver's threads are plain
/// `std` threads, this one is for the `Core`'s async surface only).
fn core_call<T, F, Fut>(rt: &tokio::runtime::Runtime, f: F) -> T
where
    F: FnOnce() -> Fut + Send,
    Fut: std::future::Future<Output = T> + Send,
    T: Send,
{
    rt.block_on(async { f().await })
}

/// Poll `Core::snapshot` until the header phase has reported a height
/// (`Headers` with `height > 0`) — the GUI bootstrap's env-warm signal.
/// The returned snapshot is still MID-SEQUENCE: the SML/sporks/chainlock/
/// scan/mempool phases run after the header pass, so the window to create
/// a wallet before the scan phase is open.
fn wait_headers_progress(core: &Core, what: &str, bound: Duration) {
    let deadline = Instant::now() + bound;
    loop {
        let snap = core.snapshot();
        if snap.sync.phase == SyncPhase::Headers && snap.sync.height > 0 {
            eprintln!(
                "{what}: headers at h{}/{} (peers={})",
                snap.sync.height, snap.sync.target_height, snap.peers.connected
            );
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: no header height within {bound:?}: phase={:?}",
            snap.sync.phase
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Poll `Core::snapshot` until the confirmed balance reaches `min_sats`
/// (the wallet was scanned and the funded coin booked).
fn wait_balance(core: &Core, min_sats: u64, what: &str, bound: Duration) {
    let deadline = Instant::now() + bound;
    loop {
        let snap = core.snapshot();
        if snap.balances.confirmed_sats >= min_sats {
            eprintln!(
                "{what}: confirmed {c} sats (unconf {u}) at h{h}/{t}",
                c = snap.balances.confirmed_sats,
                u = snap.balances.unconfirmed_sats,
                h = snap.sync.height,
                t = snap.sync.target_height
            );
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: confirmed_sats {} < {min_sats} within {bound:?} (phase={:?} h{}/{} peers={}, \
             last_error={:?}, next_retry_secs={:?})",
            snap.balances.confirmed_sats,
            snap.sync.phase,
            snap.sync.height,
            snap.sync.target_height,
            snap.peers.connected,
            snap.sync.last_error,
            snap.sync.next_retry_secs
        );
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Fund `addr` from the faucet (waits for the InstantSend lock) and mine
/// one block over it — the `restart_regtest.rs` funding shape (an
/// IS-locked tx is safe for a plain `mine`).
fn fund_and_mine(addr: &Address) {
    let addr_str = addr.display(&Params::REGTEST);
    let f = xtask_regtest("fund", &[&addr_str, "1"]);
    assert!(
        f.status.success(),
        "fund failed:\n{}\n{}",
        String::from_utf8_lossy(&f.stdout),
        String::from_utf8_lossy(&f.stderr)
    );
    let txid = String::from_utf8_lossy(&f.stdout)
        .lines()
        .find(|l| l.starts_with("fund ok"))
        .and_then(|l| l.split_whitespace().find_map(|t| t.strip_prefix("txid=")))
        .unwrap_or_else(|| {
            panic!(
                "fund stdout carries no txid: {}",
                String::from_utf8_lossy(&f.stdout)
            )
        })
        .to_string();
    assert_eq!(txid.len(), 64, "fund txid is not 64 chars");
    let m = xtask_regtest("mine", &["1"]);
    assert!(
        m.status.success(),
        "mine failed:\n{}",
        String::from_utf8_lossy(&m.stderr)
    );
    eprintln!("funded {addr_str} and mined {txid}");
}

/// The orphan window, driven exactly like the GUI bootstrap: Core #1
/// syncs WITHOUT a wallet; the wallet is created the moment the header
/// pass reports a height (mid-sequence — before the startup scan phase),
/// funded and mined; the coin must be booked. Before the fix the startup
/// sequence adopts the wallet's watch set without attaching the wallet
/// (no ledger → delivered events dropped; no `wallet_db` → the resume
/// point never persists → nothing scans past the startup tip), so the
/// coin is never credited and this asserts out at the bound.
#[test]
fn wallet_created_during_the_startup_sequence_is_scanned_and_credited() {
    let _lock = lock();

    // A FRESH harness: cross-run residue (mempool, bans) would muddy the
    // scan assertions.
    let _ = xtask_regtest("down", &[]);
    let up = xtask_regtest("up", &[]);
    assert!(
        up.status.success(),
        "regtest up failed:\n{}",
        String::from_utf8_lossy(&up.stderr)
    );
    let _env_down_on_exit = HarnessDown;
    let env = regtest_env();
    // Connect to EVERY node, exactly like the GUI bootstrap: the startup
    // mempool phase needs >=2 NODE_BLOOM peers once the wallet's watch is
    // non-empty (a single-peer connect can never settle it).
    let mut connect = Vec::new();
    for n in env["nodes"].as_array().unwrap() {
        connect.push((
            "127.0.0.1".to_string(),
            n["p2p_port"].as_u64().unwrap() as u16,
        ));
    }
    assert!(
        connect.len() >= 2,
        "env needs >=2 nodes, got {}",
        connect.len()
    );
    let connect = Some(connect);

    // The Core async surface runs on its own small runtime (the driver's
    // threads are plain std threads).
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    // ---- Core #1: fresh dir, NO wallet — the bare header sync starts
    // immediately. ----
    let dir = fresh_dir("ms");
    let (core, drv) = LiveDriver::start(cfg(&dir), connect.clone())
        .unwrap_or_else(|e| panic!("core 1: start: {e}"));
    drv.spawn_startup();
    drv.spawn_pump(Duration::from_secs(5));

    // The env-warm signal: the header pass has reported a height. The
    // startup sequence is still running here — SML, sporks, chainlock,
    // THEN the scan phase — so the wallet lands in the orphan window.
    wait_headers_progress(&core, "env warm", Duration::from_secs(90));

    // Create the wallet mid-sequence — before the startup scan phase
    // consumes the watch set.
    core_call(&rt, || {
        core.create_wallet(CreateWallet {
            name: "w".into(),
            password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
            passphrase: None,
        })
    })
    .unwrap_or_else(|e| panic!("create_wallet: {e}"));
    core_call(&rt, || {
        core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
    })
    .unwrap_or_else(|e| panic!("unlock: {e}"));
    let addr = core_call(&rt, || core.receive_address(None));
    eprintln!("wallet created mid-sequence; funding {addr:?}");
    fund_and_mine(&addr);

    // 1 RTM funded; allow fee headroom below the full 100_000_000.
    wait_balance(
        &core,
        90_000_000,
        "mid-sequence wallet",
        Duration::from_secs(240),
    );

    // Clean shutdown (bounded joins + WAL flush).
    drv.stop(core);
}
