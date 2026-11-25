//! P5-A0-F2: in-process Core restart — every new Core syncs and scans.
//!
//! P5-A2-E's live test found that in one process, Cores #3/#4 (started on
//! fresh data dirs after in-process restarts) showed `h171/171` with no
//! P2P activity and never scanned a wallet created mid-run. This test is
//! the card's repro, in ONE process against the regtest harness:
//!
//! 1. Core #1 on dir A: start + spawn the driver threads, sync to tip.
//! 2. `LiveDriver::restart` onto dir B: sync to tip.
//! 3. Restart onto dir C: create a wallet there (mid-run), fund it from
//!    the faucet, mine one block — assert C's driver dials peers, scans,
//!    and the wallet sees the funds within a bound.
//! 4. Restart onto dir D (the four-Core variant): the same wallet/fund/
//!    scan assertions.
//!
//! The test owns the harness (fresh `down` + `up`, brought down on every
//! exit — the `send.rs` E2E shape). It runs on a PLAIN thread (not a
//! tokio context): the driver's `restart`/`stop` seams `block_on` their
//! own small runtimes, which panics inside a runtime context. The Core's
//! async `fn`s (create_wallet, receive_address, snapshot) are driven on a
//! small multi-thread runtime of the test's own, one call at a time.
//!
//! Serializes behind the process-wide Core slot like every other live
//! test here (one `Core` per process).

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

fn parse_json(out: &[u8]) -> Value {
    serde_json::from_str::<Value>(&String::from_utf8_lossy(out)).unwrap_or(Value::Null)
}

fn fresh_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!("rl-restart-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// The chain tip (`getblockcount` on node 0) — what the sync must reach.
fn chain_tip() -> u32 {
    let o = xtask_regtest("rpc", &["0", "getblockcount"]);
    assert!(
        o.status.success(),
        "getblockcount failed:\n{}",
        String::from_utf8_lossy(&o.stderr)
    );
    let v = parse_json(&o.stdout);
    v.as_u64().map(|h| h as u32).unwrap_or_else(|| {
        panic!(
            "getblockcount is not a number: {}",
            String::from_utf8_lossy(&o.stdout)
        )
    })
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

/// Brings the harness down on every exit from the live test (the `send.rs`
/// E2E shape): the test restarts the env, so it must not leave a FRESH
/// env running for sibling cards.
struct HarnessDown;

impl Drop for HarnessDown {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                xtask_regtest("down", &[]);
            }))
            .is_ok();
            eprintln!(
                "restart e2e panicked; regtest down {} (env left as found)",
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
/// `Core` is an opaque unit targeting the process slot's current
/// runtime, so the closure just names the method to call.
fn core_call<T, F, Fut>(rt: &tokio::runtime::Runtime, f: F) -> T
where
    F: FnOnce() -> Fut + Send,
    Fut: std::future::Future<Output = T> + Send,
    T: Send,
{
    rt.block_on(async { f().await })
}

/// Poll `Core::snapshot` until the sync reaches steady state at `tip`
/// (the header phase completed against the regtest node).
fn wait_steady(core: &Core, tip: u32, what: &str, bound: Duration) {
    let deadline = Instant::now() + bound;
    loop {
        let snap = core.snapshot();
        if snap.sync.phase == SyncPhase::SteadyState
            && snap.sync.height >= tip
            && snap.sync.target_height >= tip
        {
            eprintln!(
                "{what}: steady at h{}/{} (peers={})",
                snap.sync.height, snap.sync.target_height, snap.peers.connected
            );
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: not steady within {bound:?}: phase={:?} h{}/{} peers={} tip={tip}",
            snap.sync.phase,
            snap.sync.height,
            snap.sync.target_height,
            snap.peers.connected
        );
        std::thread::sleep(Duration::from_secs(1));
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
            "{what}: confirmed_sats {} < {min_sats} within {bound:?} (phase={:?} h{}/{} peers={})",
            snap.balances.confirmed_sats,
            snap.sync.phase,
            snap.sync.height,
            snap.sync.target_height,
            snap.peers.connected
        );
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Fund `addr` from the faucet (waits for the InstantSend lock) and mine
/// one block over it — the `send.rs` E2E funding shape (an IS-locked tx
/// is safe for a plain `mine`).
fn fund_and_mine(addr: &Address) -> String {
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
    txid
}

/// The wallet db under `data_dir` (the first `w.sqlite` found).
fn wallet_db_path(data_dir: &Path) -> PathBuf {
    let mut stack = vec![data_dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().is_some_and(|n| n == "w.sqlite") {
                return p;
            }
        }
    }
    panic!("no wallet db under the data dir");
}

/// P6-X03 (finding 213): poll the persisted `scanned_height` until it
/// reaches `tip`. The live side no longer writes the marker — the runtime
/// does, in the transaction that books the steady round's scan batch — so
/// this is the live proof that the marker still moves (a marker that stood
/// still would re-scan the same blocks every round).
fn wait_scanned_height(data_dir: &Path, tip: u32, what: &str, bound: Duration) {
    let path = wallet_db_path(data_dir);
    let deadline = Instant::now() + bound;
    loop {
        let got = rl_store::WalletDb::open(&path)
            .ok()
            .and_then(|db| db.settings_get("scanned_height").ok().flatten())
            .and_then(|s| s.parse::<u64>().ok());
        if got.is_some_and(|h| h >= u64::from(tip)) {
            eprintln!("{what}: scanned_height {got:?} reached the tip {tip}");
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: scanned_height {got:?} did not reach the tip {tip} within {bound:?}"
        );
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// One Core: create the wallet (mid-run — the Core is already up and
/// steady), unlock, take a receive address, fund it from the faucet and
/// mine one block. Returns the funded address.
fn create_fund_wallet(rt: &tokio::runtime::Runtime, core: &Core, what: &str) -> Address {
    core_call(rt, || {
        core.create_wallet(CreateWallet {
            name: "w".into(),
            password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
            passphrase: None,
        })
    })
    .unwrap_or_else(|e| panic!("{what}: create_wallet: {e}"));
    core_call(rt, || {
        core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
    })
    .unwrap_or_else(|e| panic!("{what}: unlock: {e}"));
    let addr = core_call(rt, || core.receive_address(None));
    eprintln!("{what}: wallet created mid-run; funding {addr:?}");
    fund_and_mine(&addr);
    addr
}

/// The card's repro in one process (decision 1): Core #1 syncs on dir A,
/// restart onto B syncs, restart onto C takes a mid-run wallet that is
/// funded from the faucet and MUST be scanned and credited, and the same
/// holds for a fourth Core on dir D.
#[test]
fn restart_cores_sync_and_scan() {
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
    let p2p_port: u16 = env["nodes"][0]["p2p_port"].as_u64().unwrap() as u16;
    let connect = Some(vec![("127.0.0.1".to_string(), p2p_port)]);

    // The Core async surface runs on its own small runtime (the driver's
    // threads are plain std threads; the `restart`/`stop` seams build
    // their own current-thread runtimes, which must not sit inside a
    // runtime context).
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    // ---- Core #1: dir A, sync (no wallet — a bare header sync). ----
    let dir_a = fresh_dir("a");
    let (core, drv) = LiveDriver::start(cfg(&dir_a), connect.clone())
        .unwrap_or_else(|e| panic!("core 1 (A): start: {e}"));
    drv.spawn_startup();
    drv.spawn_pump(Duration::from_secs(5));
    let tip = chain_tip();
    eprintln!("core 1 (A): syncing to tip {tip}");
    wait_steady(&core, tip, "core 1 (A)", Duration::from_secs(120));

    // ---- Core #2: restart onto dir B, sync. ----
    let dir_b = fresh_dir("b");
    let (core, drv) = drv
        .restart(core, cfg(&dir_b), None)
        .unwrap_or_else(|e| panic!("core 2 (B): restart: {e}"));
    drv.spawn_startup();
    drv.spawn_pump(Duration::from_secs(5));
    let tip = chain_tip();
    eprintln!("core 2 (B): syncing to tip {tip}");
    wait_steady(&core, tip, "core 2 (B)", Duration::from_secs(120));

    // ---- Core #3: restart onto dir C; the wallet is created MID-RUN,
    // funded from the faucet, and must be scanned + credited. ----
    let dir_c = fresh_dir("c");
    let (core, drv) = drv
        .restart(core, cfg(&dir_c), None)
        .unwrap_or_else(|e| panic!("core 3 (C): restart: {e}"));
    drv.spawn_startup();
    drv.spawn_pump(Duration::from_secs(5));
    let tip = chain_tip();
    wait_steady(&core, tip, "core 3 (C)", Duration::from_secs(120));
    create_fund_wallet(&rt, &core, "core 3 (C)");
    // 1 RTM funded; allow fee headroom below the full 100_000_000.
    wait_balance(&core, 90_000_000, "core 3 (C)", Duration::from_secs(180));
    // A SECOND fund on the same wallet: its coin lands in a LATER block,
    // which only the pump's steady scan (step 2, from the persisted
    // resume point the appear rescan left behind) can deliver — the
    // appear rescan itself is one-shot (P5-A0-F2's residual gap). The
    // new address sits inside the wallet's existing gap window, so no
    // watch growth fires; the side's own step-2 cursor must move.
    let addr2 = core_call(&rt, || core.receive_address(None));
    eprintln!("core 3 (C): second fund to {addr2:?}");
    fund_and_mine(&addr2);
    wait_balance(
        &core,
        180_000_000,
        "core 3 (C) second fund",
        Duration::from_secs(180),
    );
    // P6-X03: the steady round that booked the second coin also stored
    // its resume marker (one transaction) — it reaches the new tip.
    wait_scanned_height(
        &dir_c,
        chain_tip(),
        "core 3 (C) steady marker",
        Duration::from_secs(60),
    );

    // ---- Core #4: the four-Core variant — restart onto dir D and
    // repeat the wallet/fund/scan assertions. ----
    let dir_d = fresh_dir("d");
    let (core, drv) = drv
        .restart(core, cfg(&dir_d), None)
        .unwrap_or_else(|e| panic!("core 4 (D): restart: {e}"));
    drv.spawn_startup();
    drv.spawn_pump(Duration::from_secs(5));
    let tip = chain_tip();
    wait_steady(&core, tip, "core 4 (D)", Duration::from_secs(120));
    create_fund_wallet(&rt, &core, "core 4 (D)");
    wait_balance(&core, 90_000_000, "core 4 (D)", Duration::from_secs(180));

    // Clean shutdown (bounded joins + WAL flush).
    drv.stop(core);
}
