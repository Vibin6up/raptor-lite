//! P6-X77 (Michael 11-27): while a newly restored wallet's FIRST scan runs
//! (re-check passes included), `Core::draft_send` — Send and Send all — is
//! refused with the typed `CoreError::FirstScanPending`; the same requests
//! are allowed once the scan has settled, and a later catch-up of a few
//! blocks never blocks. The guard reuses X61's settled state
//! (`consolidate::plan::scan_settled`): the latest sync has reached its
//! target and no range below the store base is left uncovered — so a
//! normal appear scan (its report sits at its own tip) leaves the wallet
//! settled-shaped: a few new blocks put it briefly back to "still syncing"
//! while the catch-up batch runs (the same window X61's consolidation gate
//! shows), never the first-scan debt. Before any sync event (`Idle` at
//! 0/0 — a CLI one-shot send planning from the stored ledger, or the GUI
//! onboarding screens before they release) the draft goes, as before.
//!
//! Live regtest, the `restore_regtest.rs` shape: the test owns a FRESH
//! harness (down + up, down on every exit). The repro mirrors
//! `restore_books_coin_mined_before_first_scan` — the coin is mined before
//! any wallet exists and M12 is restored into a fresh Core before its
//! first scan — with two additions that make the window observable: empty
//! blocks are mined first (scan debt), and the restore's `birthday` is
//! early in the chain, so the first scan spans most of it (PLAN §6.9's
//! small-window birthday would settle in a blink). While that window
//! lasts, drafts are refused; after it, they go.
//!
//! Serializes behind the process-wide Core slot like every other live
//! test here (one `Core` per process).

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use rl_core::api::{
    Core, CoreConfig, CoreError, Draft, RestoreSource, RestoreWallet, SecretString, SendAmount,
    SendRequest, SyncPhase,
};
use rl_core::driver::LiveDriver;
use rl_core::{Address, Chain, Params};
use rl_wallet::keys::{Keychain, Mnemonic};
use serde_json::Value;

/// The BIP39 test vector (passphrase empty) — closed lane: test vectors only.
const M12: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

/// 1 RTM in satoshis (the faucet funds whole RTM).
const ONE_RTM_SATS: u64 = 100_000_000;

/// Empty blocks mined before the coin: the restored wallet's first-scan
/// debt (the unsettled window must outlive the test's polling cadence).
const SCAN_DEBT_BLOCKS: &str = "300";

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
    serde_json::from_slice(out)
        .unwrap_or_else(|e| panic!("json: {e}: {} (first 200)", String::from_utf8_lossy(out)))
}

fn fresh_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!("rl-x77-{tag}-{}-{nanos}", std::process::id()));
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
                "x77 e2e panicked; regtest down {} (env left as found)",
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

/// Stops the Core on EVERY exit — including a panic. A panic skips the
/// test's explicit stop, and the Core holds the process-wide slot. `stop`
/// is synchronous (bounded joins + a small runtime of its own) and safe on
/// the unwind path behind `catch_unwind`.
struct CoreStop {
    drv: Option<LiveDriver>,
    core: Option<Core>,
}

impl CoreStop {
    fn start(cfg: CoreConfig, connect: Option<Vec<(String, u16)>>) -> Self {
        let (core, drv) = LiveDriver::start(cfg, connect).unwrap_or_else(|e| panic!("start: {e}"));
        Self {
            drv: Some(drv),
            core: Some(core),
        }
    }

    fn core(&self) -> &Core {
        self.core
            .as_ref()
            .unwrap_or_else(|| panic!("core already stopped"))
    }

    fn drv(&self) -> &LiveDriver {
        self.drv
            .as_ref()
            .unwrap_or_else(|| panic!("drv already stopped"))
    }

    /// Explicit, clean shutdown (bounded joins + WAL flush).
    fn stop(mut self) {
        if let (Some(core), Some(drv)) = (self.core.take(), self.drv.take()) {
            drv.stop(core);
        }
    }
}

impl Drop for CoreStop {
    fn drop(&mut self) {
        let (core, drv) = (self.core.take(), self.drv.take());
        let (Some(core), Some(drv)) = (core, drv) else {
            return; // stop() already ran
        };
        let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            drv.stop(core);
        }))
        .is_ok();
        eprintln!(
            "x77 e2e: CoreStop: stop-on-drop {} (panic path)",
            if ok { "ok" } else { "FAILED" }
        );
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

/// Poll `Core::snapshot` until the sync reaches steady state at `tip`.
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
/// (the wallet was scanned and the pre-mined coin booked).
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

/// Fund `addr` from the faucet (waits for the InstantSend lock) WITHOUT
/// mining — the caller mines over it. An IS-locked tx is safe for a
/// plain `mine`.
fn faucet_fund(addr: &str) {
    let f = xtask_regtest("fund", &[addr, "1"]);
    assert!(
        f.status.success(),
        "fund failed:\n{}{}",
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
    eprintln!("x77 e2e: faucet funded {addr} (txid={txid}, IS-locked, unmined)");
}

/// Mine one block over whatever is IS-locked in the mempool.
fn mine_one() {
    let m = xtask_regtest("mine", &["1"]);
    assert!(
        m.status.success(),
        "mine failed:\n{}",
        String::from_utf8_lossy(&m.stderr)
    );
}

/// The block's `time` (Unix seconds) — the restore's birthday input.
fn block_time(height: u32) -> i64 {
    let h = xtask_regtest("rpc", &["0", "getblockhash", &height.to_string()]);
    assert!(
        h.status.success(),
        "getblockhash {height} failed:\n{}",
        String::from_utf8_lossy(&h.stderr)
    );
    let hash = String::from_utf8_lossy(&h.stdout).trim().to_string();
    let b = xtask_regtest("rpc", &["0", "getblock", &hash]);
    assert!(
        b.status.success(),
        "getblock {hash} failed:\n{}",
        String::from_utf8_lossy(&b.stderr)
    );
    parse_json(&b.stdout)["time"].as_i64().unwrap_or_else(|| {
        panic!(
            "getblock {hash} has no time: {}",
            String::from_utf8_lossy(&b.stdout)
        )
    })
}

/// Warm-up phase (P5-A2-E's two-phase shape, sequential in one process):
/// an empty-wallet Core syncs the FRESH env to steady state, so the
/// restore Core's block scan runs against a settled env (on a cold env
/// the scan peers connect but fetch zero blocks — observed on base).
fn warm_env(connect: Option<Vec<(String, u16)>>) {
    let dir = fresh_dir("warm");
    let cs = CoreStop::start(cfg(&dir), connect);
    cs.drv().spawn_startup();
    cs.drv().spawn_pump(Duration::from_secs(5));
    wait_steady(cs.core(), chain_tip(), "warm-up", Duration::from_secs(180));
    cs.stop();
    eprintln!("x77 e2e: warm-up done (empty core reached steady and stopped)");
}

/// The M12 external address at `index`, derived exactly as a restored
/// wallet would (the same `Keychain` path `restore_wallet` uses: account
/// 0, empty passphrase, regtest params).
fn m12_addr(index: u32) -> Address {
    let m = Mnemonic::from_words(M12).unwrap_or_else(|e| panic!("M12: {e}"));
    let kc = Keychain::from_mnemonic(&m, "", &Params::REGTEST)
        .unwrap_or_else(|e| panic!("derive M12: {e}"));
    let s = kc
        .address(0, false, index, &Params::REGTEST)
        .unwrap_or_else(|e| panic!("M12 address idx{index}: {e}"));
    Address::parse(&s, &Params::REGTEST).unwrap_or_else(|e| panic!("parse {s}: {e}"))
}

/// A draft request to `to`: `amount`, default fee rate, no future wrapper.
fn req(amount: SendAmount, to: &Address) -> SendRequest {
    SendRequest {
        to: to.clone(),
        amount,
        label: None,
        fee_rate_sats_per_vb: None,
        future: None,
    }
}

/// The card's repro, live: a coin is mined before any wallet exists; the
/// restored wallet's FIRST scan (spanning most of the chain, re-check
/// passes included) runs while drafts are refused with
/// `CoreError::FirstScanPending` — Send and Send all alike; once the scan
/// has settled the same requests draft; a later catch-up of a few blocks
/// never blocks. Red before the guard: the first drafts fail with coin
/// errors (no spendable coins yet) or even succeed on partial coins —
/// never with the typed refusal.
#[test]
fn send_and_send_all_refuse_until_the_first_scan_has_settled() {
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
    // Every harness node's p2p port: the regtest mempool phase dials the
    // supplied endpoints directly (no discovery) and needs at least TWO.
    let endpoints: Vec<(String, u16)> = env["nodes"]
        .as_array()
        .expect("env has no nodes")
        .iter()
        .map(|n| {
            (
                "127.0.0.1".to_string(),
                n["p2p_port"].as_u64().expect("p2p_port") as u16,
            )
        })
        .collect();
    assert!(
        endpoints.len() >= 2,
        "the regtest mempool phase needs >=2 supplied endpoints: {env}"
    );
    let connect = Some(endpoints);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    warm_env(connect.clone());

    // Scan debt: empty blocks BEFORE any wallet exists, then the coin on
    // the M12 index-0 address, then two more blocks over it (a fresh scan
    // cannot advance the chain TIP itself on a fresh env, observed on
    // base — the coin sits at tip−1).
    let debt = xtask_regtest("mine", &[SCAN_DEBT_BLOCKS]);
    assert!(
        debt.status.success(),
        "mine {SCAN_DEBT_BLOCKS} failed:\n{}",
        String::from_utf8_lossy(&debt.stderr)
    );
    let coin_addr = m12_addr(0);
    faucet_fund(&coin_addr.display(&Params::REGTEST));
    mine_one();
    mine_one();
    let tip = chain_tip();
    eprintln!("x77 e2e: debt + coin mined; tip h{tip}");

    // ---- Fresh Core; restore BEFORE the first scan. ----
    let dir = fresh_dir("single");
    let cs = CoreStop::start(cfg(&dir), connect.clone());
    cs.drv().spawn_startup();
    cs.drv().spawn_pump(Duration::from_secs(5));
    // The birthday is EARLY in the chain (block 1's time), so the first
    // scan starts near the base and spans the debt — an observable window
    // (PLAN §6.9's small-window birthday would settle in a blink).
    let birthday = block_time(1);
    let core = cs.core();
    core_call(&rt, || {
        core.restore_wallet(RestoreWallet {
            name: "w".into(),
            password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
            source: RestoreSource::Mnemonic {
                words: M12.to_string(),
                passphrase: None,
            },
            birthday: Some(birthday),
        })
    })
    .unwrap_or_else(|e| panic!("restore_wallet: {e}"));
    core_call(&rt, || {
        core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
    })
    .unwrap_or_else(|e| panic!("unlock: {e}"));
    eprintln!("x77 e2e: M12 restored (birthday {birthday}); first scan running");

    // Before the headers link the report reads 0/0 settled-shaped — the
    // same shape as a CLI one-shot send planning from the stored ledger
    // (X61's documented pre-sync case; the GUI's onboarding screens hold
    // the user until a scan reports, so Send is unreachable there). Wait
    // until the first scan has OPENED its debt (a target exists and a
    // range below the store base is uncovered, or the height sits below
    // the target); from there, drafts must be refused until it settles.
    let start_deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let snap = core.snapshot();
        let debt_open = snap.sync.target_height > 0
            && (snap.sync.uncovered_below.is_some() || snap.sync.height < snap.sync.target_height);
        if debt_open {
            eprintln!(
                "x77 e2e: first scan started (phase={:?} h{}/{}, uncovered={:?})",
                snap.sync.phase,
                snap.sync.height,
                snap.sync.target_height,
                snap.sync.uncovered_below
            );
            break;
        }
        assert!(
            Instant::now() < start_deadline,
            "the first scan never started"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    let to = m12_addr(1);
    let to_str = to.display(&Params::REGTEST);

    // ---- While the first scan runs: Send and Send all are refused. ----
    let mut saw_sats_refusal = false;
    let mut saw_max_refusal = false;
    let deadline = Instant::now() + Duration::from_secs(300);
    // The loop exits only through a settled draft (the refuse arms keep
    // polling; the deadline panics), so the break carries the settle
    // marker out.
    let settled_sats_draft: Draft = loop {
        let r = core_call(&rt, || {
            core.draft_send(req(SendAmount::Sats(90_000_000), &to))
        });
        match r {
            Err(CoreError::FirstScanPending) => {
                if !saw_sats_refusal {
                    // Pin the unsettled shape of the report at the refusal —
                    // the same predicate the guard (and X61) settle on:
                    // height below target, or a range below the store base
                    // still uncovered.
                    let snap = core.snapshot();
                    assert!(
                        snap.sync.uncovered_below.is_some()
                            || snap.sync.height < snap.sync.target_height,
                        "refused while the latest sync reads settled: phase={:?} h{}/{} uncovered={:?}",
                        snap.sync.phase,
                        snap.sync.height,
                        snap.sync.target_height,
                        snap.sync.uncovered_below
                    );
                    saw_sats_refusal = true;
                    eprintln!(
                        "x77 e2e: Send refused (FirstScanPending) while the first scan runs \
                         (phase={:?} h{}/{} peers={})",
                        snap.sync.phase,
                        snap.sync.height,
                        snap.sync.target_height,
                        snap.peers.connected
                    );
                }
                if !saw_max_refusal {
                    let rm = core_call(&rt, || core.draft_send(req(SendAmount::Max, &to)));
                    match rm {
                        Err(CoreError::FirstScanPending) => {
                            saw_max_refusal = true;
                            eprintln!("x77 e2e: Send all refused (FirstScanPending) too");
                        }
                        other => panic!(
                            "Send all must be refused with FirstScanPending while the first scan \
                             runs, got {other:?}"
                        ),
                    }
                }
            }
            // No other error may win while the scan is unsettled (the guard
            // sits before coin selection): a coin error here means the
            // guard is missing (the red shape) or ordered too late.
            Err(other) => panic!(
                "while the first scan is running, drafts must be refused with FirstScanPending, \
                 got {other:?}"
            ),
            Ok(d) => {
                // The scan settled: this draft is the settle marker.
                break d;
            }
        }
        assert!(
            Instant::now() < deadline,
            "the first scan neither refused the drafts nor settled within {deadline:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        saw_sats_refusal && saw_max_refusal,
        "the first-scan window must refuse Send AND Send all \
         (scan debt too small to observe the window?)"
    );

    // ---- Settled: the pre-mined coin is booked; the latest sync is
    // settled-shaped (the guard's own predicate, read back from the
    // public snapshot). ----
    wait_balance(
        core,
        ONE_RTM_SATS,
        "first scan booked the coin",
        Duration::from_secs(300),
    );
    let snap = core.snapshot();
    assert!(
        snap.sync.uncovered_below.is_none() && snap.sync.height >= snap.sync.target_height,
        "the first scan has not settled: phase={:?} h{}/{} uncovered={:?}",
        snap.sync.phase,
        snap.sync.height,
        snap.sync.target_height,
        snap.sync.uncovered_below
    );
    let d = settled_sats_draft;
    assert!(
        !d.outputs.is_empty(),
        "the settled Sats draft is a real draft"
    );
    eprintln!(
        "x77 e2e: send allowed after settle (draft {} to {}, {} bytes)",
        d.id.0, to_str, d.size_bytes
    );

    // ---- Allowed after settle: Send all too (Core sizes it). ----
    let dm = core_call(&rt, || core.draft_send(req(SendAmount::Max, &to)))
        .expect("Send all is allowed once the first scan has settled");
    assert!(!dm.outputs.is_empty(), "the Max draft is a real draft");
    eprintln!(
        "x77 e2e: Send all allowed after settle (draft {}, recipient {} sats)",
        dm.id.0,
        dm.outputs.iter().filter_map(|o| o.value_sats).sum::<u64>()
    );

    // ---- A later catch-up of a few blocks never blocks: the first-scan
    // debt is gone (`uncovered_below` stays None), so a few new blocks only
    // put the wallet briefly back to "still syncing" while its catch-up
    // batch runs — the same window X61's consolidation gate shows — and
    // the draft goes as soon as it converges. ----
    mine_one();
    mine_one();
    let catchup_deadline = Instant::now() + Duration::from_secs(120);
    let mut saw_catchup_refusal = false;
    let d2 = loop {
        match core_call(&rt, || core.draft_send(req(SendAmount::Max, &to))) {
            Err(CoreError::FirstScanPending) => {
                let snap = core.snapshot();
                assert!(
                    snap.sync.uncovered_below.is_none(),
                    "a catch-up must not reopen the first-scan debt: uncovered={:?}",
                    snap.sync.uncovered_below
                );
                if !saw_catchup_refusal {
                    saw_catchup_refusal = true;
                    eprintln!(
                        "x77 e2e: catch-up still syncing (phase={:?} h{}/{}), waiting for the batch",
                        snap.sync.phase, snap.sync.height, snap.sync.target_height
                    );
                }
                assert!(
                    Instant::now() < catchup_deadline,
                    "the catch-up never converged"
                );
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            Err(other) => panic!("a normal catch-up must not fail a draft, got {other:?}"),
            Ok(d) => break d,
        }
    };
    assert!(!d2.outputs.is_empty(), "the catch-up draft is a real draft");
    let snap = core.snapshot();
    eprintln!(
        "x77 e2e: catch-up draft allowed (phase={:?} h{}/{}; brief window seen: {})",
        snap.sync.phase, snap.sync.height, snap.sync.target_height, saw_catchup_refusal
    );

    // Clean shutdown (bounded joins + WAL flush); the harness goes down
    // via `_env_down_on_exit`.
    cs.stop();
}
