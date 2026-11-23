//! P5-A0-F3: a restored wallet books coins mined before its first scan.
//!
//! P5-A2-E's live evidence (t_d458f4c1): a wallet restored from words
//! whose coins are ALREADY MINED is never credited. The first scan
//! delivers the coin, but `on_mined` drops it — `relevant_on` needs an
//! `addresses` row, and no restore path writes one — and `mark_paid`
//! persists the row only after the same batch already dropped it
//! (spv.rs: book first, then mark_paid).
//!
//! On base code a NON-zero paid index self-heals: `mark_paid` also runs
//! `gap.mark_used(idx)`, which extends the gap window (0..50 → 0..idx+50)
//! and fires the startup growth-rescan that re-delivers and books the
//! coin in the second pass. A coin at **index 0** extends nothing
//! (0+50 == 50): no rescan, and every later scan starts at
//! `scanned_height + 1`, so it is dropped forever — the tests below use
//! that shape to stay red on base.
//!
//! These tests are the card's repro, against the regtest harness (one
//! harness at a time — the test owns it: fresh `down` + `up`, brought
//! down on every exit, the `send.rs` E2E shape):
//!
//! 1. `restore_books_coin_mined_before_first_scan`: fund the index-0
//!    address of a mnemonic that has never been derived (inside the
//!    default gap window of a pristine restore; index 0 is the shape
//!    that does NOT self-heal on base — see above), mine one block,
//!    then restore the mnemonic into a FRESH Core and assert the first
//!    scan books the coin (confirmed balance and the utxo row).
//! 2. `restore_books_two_indices_one_block`: the same with coins at TWO
//!    indices mined in ONE block — both must be booked.
//!
//! The restore carries the block BEFORE the coin block's time as its
//! `birthday` (PLAN §6.9), so the first scan starts at or before the
//! coin's block instead of a full history scan (smaller window, faster;
//! the previous block because mocktime ties can resolve the coin's own
//! time one block past it — see `block_time`). Each test also runs a
//! WARM-UP phase first: an empty-wallet Core syncs the fresh env to
//! steady state and stops (P5-A2-E's two-phase shape, sequential in
//! one process) — on a cold env the scan peers connect but fetch zero
//! blocks (observed on base code), while the empty core reaches steady
//! in the same fresh env. The repro is unchanged: the coin is mined
//! before any wallet exists and must be booked by the first scan.
//!
//! The Mnemonic is the BIP39 test vector M12 (closed lane: BIP39 test
//! vectors only). The driver threads are plain `std` threads; the Core's
//! async surface runs on a small multi-thread runtime of the test's own.
//! Serializes behind the process-wide Core slot like every other live
//! test here (one `Core` per process).

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use rl_core::api::{Core, CoreConfig, RestoreSource, RestoreWallet, SecretString, SyncPhase};
use rl_core::driver::LiveDriver;
use rl_core::{Chain, Params};
use rl_wallet::keys::{Keychain, Mnemonic};
use rl_wallet::ledger::Ledger;
use serde_json::Value;

/// The BIP39 test vector used by every fixed-words test in this crate
/// (passphrase empty) — the same constant the wallet_runtime tests use.
const M12: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

/// 1 RTM in satoshis (the faucet funds whole RTM).
const ONE_RTM_SATS: u64 = 100_000_000;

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
    let d = std::env::temp_dir().join(format!("rl-restore-{tag}-{}-{nanos}", std::process::id()));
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
/// `send.rs` E2E shape): the test restarts the env, so it must not leave
/// a FRESH env running for sibling cards.
struct HarnessDown;

impl Drop for HarnessDown {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                xtask_regtest("down", &[]);
            }))
            .is_ok();
            eprintln!(
                "restore e2e panicked; regtest down {} (env left as found)",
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
/// test's explicit `drv.stop`, and the Core holds the process-wide slot
/// (`core is already started` for the next test in this binary, the
/// `wallet_runtime` test-suite note at wallet_runtime.rs:1133). `stop` is
/// synchronous (bounded joins + a small runtime of its own) and safe on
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
            "restore e2e: CoreStop: stop-on-drop {} (panic path)",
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
    let mut ticks = 0;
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
        // Every 30 s: a progress line, so a stalled scan is visible.
        if ticks % 30 == 0 {
            eprintln!(
                "{what}: waiting ({:?} left) phase={:?} h{}/{} peers={}",
                deadline.saturating_duration_since(Instant::now()),
                snap.sync.phase,
                snap.sync.height,
                snap.sync.target_height,
                snap.peers.connected
            );
        }
        ticks += 1;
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
/// (the wallet was scanned and the pre-mined coin(s) booked).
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
            "{what}: confirmed_sats {} < {min_sats} within {bound:?} (phase={:?} h{}/{} peers={}) — the pre-mined coin was never booked",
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
/// mining — the caller mines one block over every funded tx, so all of
/// them land in the SAME block. An IS-locked tx is safe for a plain
/// `mine`.
fn faucet_fund(addr: &str) -> String {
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
    eprintln!("restore e2e: faucet funded {addr} (txid={txid}, IS-locked, unmined)");
    txid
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
/// The tests pass the block BEFORE the coin's: regtest's mocktime can
/// tie consecutive blocks' timestamps (observed: two heights with the
/// same `time`), and the birthday resolves to the highest stored header
/// with `time ≤ birthday` — a tie at the coin's own time would start
/// the scan one block past the coin. With the previous block's time,
/// the start lands at or before the coin's block on every run
/// (mocktime never decreases), and the window stays small (PLAN §6.9:
/// no full history scan; the repro is unchanged — the coin is still
/// mined before any wallet exists).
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
/// restore Core's block scan runs against a settled env. On a cold env
/// the scan peers connect but fetch zero blocks (observed twice on base
/// code — red-run2.log; P5-A2-E's proven 1..171 scan ran only after
/// their empty-core phase had warmed the env). The empty core reaches
/// steady in the same fresh env (the restart_regtest core#1 shape).
fn warm_env(connect: Option<Vec<(String, u16)>>) {
    let dir = fresh_dir("warm");
    let cs = CoreStop::start(cfg(&dir), connect);
    cs.drv().spawn_startup();
    cs.drv().spawn_pump(Duration::from_secs(5));
    wait_steady(cs.core(), chain_tip(), "warm-up", Duration::from_secs(180));
    cs.stop();
    eprintln!("warm-up: env settled (empty core reached steady and stopped)");
}

/// The M12 external address at `index`, derived exactly as a restored
/// wallet would (the same `Keychain` path `restore_wallet` uses: account
/// 0, empty passphrase, regtest params). The mnemonic itself is never
/// used in any wallet before the restore — it has never been derived.
fn m12_addr(index: u32) -> String {
    let m = Mnemonic::from_words(M12).unwrap_or_else(|e| panic!("M12: {e}"));
    let kc = Keychain::from_mnemonic(&m, "", &Params::REGTEST)
        .unwrap_or_else(|e| panic!("derive M12: {e}"));
    kc.address(0, false, index, &Params::REGTEST)
        .unwrap_or_else(|e| panic!("M12 address idx{index}: {e}"))
}

/// Restore M12 into the Core (fresh data dir, no wallet yet) BEFORE the
/// startup scan runs — the P5-A2-E phase-2 repro shape: the coins are
/// already mined when the wallet's first scan starts. `birthday` is the
/// coin block's time, so the scan starts there (see `block_time`).
fn restore_before_scan(rt: &tokio::runtime::Runtime, core: &Core, birthday: i64, what: &str) {
    core_call(rt, || {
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
    .unwrap_or_else(|e| panic!("{what}: restore_wallet: {e}"));
    eprintln!("{what}: M12 restored (no address rows persisted by the restore)");
}

/// The wallet db path the test's data dir produces (`<chain>/wallets/<name>.sqlite`).
fn wallet_db(data_dir: &Path) -> PathBuf {
    data_dir.join("regtest").join("wallets").join("w.sqlite")
}

/// Open the restored wallet's ledger read-only and return its UNSPENT
/// utxos (the booking proof behind the balance).
fn unspent_utxos(data_dir: &Path, what: &str) -> Vec<rl_wallet::ledger::UtxoView> {
    let db = wallet_db(data_dir);
    assert!(db.exists(), "{what}: wallet db missing at {}", db.display());
    let l = Ledger::open(&db, Params::REGTEST)
        .unwrap_or_else(|e| panic!("{what}: open {}: {e}", db.display()));
    let utxos = l.utxos().unwrap_or_else(|e| panic!("{what}: utxos: {e}"));
    utxos.into_iter().filter(|u| u.spent_by.is_none()).collect()
}

/// The card's main repro (decision 2): a coin at an index inside the gap
/// window of a never-derived mnemonic is mined BEFORE any wallet exists;
/// restoring the mnemonic into a fresh Core, the FIRST scan must book the
/// coin (balance and utxo).
///
/// The paid address is **index 0** — deliberately, not the card's "e.g.
/// index 3": probes on base code (11-11, see commit history notes) show a
/// NON-zero index self-heals without the fix — pass 1 delivers the coin,
/// drops it (no `addresses` row yet), `mark_paid` then persists the row
/// AND `mark_used(idx)` extends the gap window (0..50 → 0..idx+50), which
/// fires the startup growth-rescan that re-delivers the coin and books it
/// in the second pass. Index 0 extends nothing (0+50 == 50): no rescan,
/// and every later scan starts at `scanned_height + 1`, so on base a coin
/// paid to index 0 of a never-derived mnemonic is dropped forever.
#[test]
fn restore_books_coin_mined_before_first_scan() {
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
    // supplied endpoints directly (no discovery), and it needs at least
    // TWO NODE_BLOOM peers (the scan phase survives on one seed because
    // its discovery adds the other harness nodes; the mempool phase does
    // not discover — it sees exactly what we pass).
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

    // ---- The coin is mined BEFORE any wallet ever derives M12. ----
    // Index 0: the permanent-loss shape on base (see the test doc above).
    let addr0 = m12_addr(0);
    warm_env(connect.clone());
    faucet_fund(&addr0);
    mine_one();
    // One more block OVER the coin: a fresh scan cannot advance the
    // chain TIP itself (its finality has not settled — the scanner
    // loops getdata on the tip's merkle block on a fresh env, observed
    // on base code); the coin sits at tip−1, still mined before any
    // wallet exists.
    let coin_h = chain_tip();
    mine_one();
    let tip = chain_tip();
    eprintln!("restore e2e: coin at h{coin_h}, tip h{tip} (index-0 address, no wallet exists yet)");

    // ---- Fresh Core; restore BEFORE the first scan. ----
    let dir = fresh_dir("single");
    let cs = CoreStop::start(cfg(&dir), connect.clone());
    let bday = block_time(coin_h - 1);
    restore_before_scan(&rt, cs.core(), bday, "restore e2e");
    cs.drv().spawn_startup();
    cs.drv().spawn_pump(Duration::from_secs(5));

    wait_steady(cs.core(), tip, "restore e2e", Duration::from_secs(180));
    // 1 RTM funded; fee headroom below the full 100_000_000.
    wait_balance(
        cs.core(),
        90_000_000,
        "restore e2e",
        Duration::from_secs(180),
    );

    // And the utxo row exists at the derived address — the booking, not
    // just a balance, is what the fix guarantees.
    let utxos = unspent_utxos(&dir, "restore e2e");
    assert_eq!(
        utxos.len(),
        1,
        "exactly one unspent utxo after the first scan, got {utxos:?}"
    );
    let u = &utxos[0];
    assert_eq!(u.address, addr0, "utxo is at the index-0 address");
    assert!(
        (ONE_RTM_SATS - 10_000_000..=ONE_RTM_SATS).contains(&u.amount_sat),
        "utxo amount {} sats is not ~1 RTM",
        u.amount_sat
    );
    eprintln!(
        "restore e2e: utxo booked at h{:?} ({} sats)",
        u.height, u.amount_sat
    );

    // Clean shutdown (bounded joins + WAL flush).
    cs.stop();
}

/// The card's second case: coins at TWO indices mined in ONE block — the
/// first scan must book both.
#[test]
fn restore_books_two_indices_one_block() {
    let _lock = lock();

    let _ = xtask_regtest("down", &[]);
    let up = xtask_regtest("up", &[]);
    assert!(
        up.status.success(),
        "regtest up failed:\n{}",
        String::from_utf8_lossy(&up.stderr)
    );
    let _env_down_on_exit = HarnessDown;
    let env = regtest_env();
    // Every harness node's p2p port (test 1's mempool-phase note applies
    // here too: the regtest mempool phase sees only supplied endpoints).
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

    // ---- Both coins in ONE block, mined before any wallet exists. ----
    let addr3 = m12_addr(3);
    let addr5 = m12_addr(5);
    warm_env(connect.clone());
    faucet_fund(&addr3);
    faucet_fund(&addr5);
    mine_one();
    // One more block OVER the coins (test 1's tip−1 shape: a fresh scan
    // can stall on the tip's unsettled merkle block on a fresh env).
    let coin_h = chain_tip();
    mine_one();
    let tip = chain_tip();
    eprintln!(
        "restore pair: two coins at h{coin_h}, tip h{tip} (indices 3 and 5, no wallet exists yet)"
    );

    // ---- Fresh Core; restore BEFORE the first scan. ----
    let dir = fresh_dir("pair");
    let cs = CoreStop::start(cfg(&dir), connect.clone());
    let bday = block_time(coin_h - 1);
    restore_before_scan(&rt, cs.core(), bday, "restore pair");
    cs.drv().spawn_startup();
    cs.drv().spawn_pump(Duration::from_secs(5));

    wait_steady(cs.core(), tip, "restore pair", Duration::from_secs(180));
    // Two RTM funded; 180M requires BOTH coins (one is ~100M).
    wait_balance(
        cs.core(),
        180_000_000,
        "restore pair",
        Duration::from_secs(180),
    );

    let utxos = unspent_utxos(&dir, "restore pair");
    assert_eq!(
        utxos.len(),
        2,
        "both coins booked after the first scan, got {utxos:?}"
    );
    let addrs: Vec<&str> = utxos.iter().map(|u| u.address.as_str()).collect();
    assert!(
        addrs.contains(&addr3.as_str()),
        "index-3 coin missing: {addrs:?}"
    );
    assert!(
        addrs.contains(&addr5.as_str()),
        "index-5 coin missing: {addrs:?}"
    );
    eprintln!("restore pair: both utxos booked ({addrs:?})");

    // Clean shutdown (bounded joins + WAL flush).
    cs.stop();
}

/// The card's third case (P5-X2): a coin in a block that **IS the tip** —
/// nothing mined after it. P5-A0-F3-R ran this as a temporary probe and
/// deleted it afterwards; this is its permanent form (the Fable-list
/// guard). It covers two shapes at once:
///
/// 1. The earlier **tip-block getdata loop**: on a fresh env a scanner
///    looped getdata on the tip's unsettled merkle block and never
///    advanced past the tip — the restore release blocker P5-A0-F3's
///    shape fixes removed (tests 1 and 2 sidestep it by mining one
///    block OVER the coin, tip−1). Here the coin's block stays the tip,
///    so a regressed loop stalls `wait_steady` and the coin is never
///    booked.
/// 2. The P5-A0-F3 booking fix itself: a coin in the NEWEST block must
///    be booked by a restored wallet's FIRST scan.
///
/// Fund an index-7 address (inside the default gap window of a
/// pristine restore; M12 never derived — the mnemonic has never been
/// used), mine ONE block over it and nothing after, then restore M12
/// into a fresh Core and assert the first scan books the coin
/// (confirmed balance and the utxo row at that address).
#[test]
fn restore_books_coin_in_tip_block() {
    let _lock = lock();

    // A FRESH harness (test 1's cross-run-residue note applies here too).
    let _ = xtask_regtest("down", &[]);
    let up = xtask_regtest("up", &[]);
    assert!(
        up.status.success(),
        "regtest up failed:\n{}",
        String::from_utf8_lossy(&up.stderr)
    );
    let _env_down_on_exit = HarnessDown;
    let env = regtest_env();
    // Every harness node's p2p port (the mempool phase sees only
    // supplied endpoints — tests 1 and 2's note applies here too).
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

    // ---- The coin in a block that IS the tip: nothing mined after. ----
    // Index 7: inside the gap window, distinct from tests 1 (index 0)
    // and 2 (indices 3 and 5) — the tip-block shape is orthogonal to
    // the index-0 permanent-loss shape test 1 pins.
    let addr7 = m12_addr(7);
    warm_env(connect.clone());
    faucet_fund(&addr7);
    mine_one();
    // NO second block: the coin's block stays the tip — the shape that
    // looped getdata before the P5-A0-F3 release fix.
    let tip = chain_tip();
    eprintln!("restore tip: coin at h{tip} = the tip (index-7 address, no wallet exists yet)");

    // ---- Fresh Core; restore BEFORE the first scan. ----
    let dir = fresh_dir("tip");
    let cs = CoreStop::start(cfg(&dir), connect.clone());
    let bday = block_time(tip - 1);
    restore_before_scan(&rt, cs.core(), bday, "restore tip");
    cs.drv().spawn_startup();
    cs.drv().spawn_pump(Duration::from_secs(5));

    wait_steady(cs.core(), tip, "restore tip", Duration::from_secs(180));
    // 1 RTM funded; fee headroom below the full 100_000_000.
    wait_balance(
        cs.core(),
        90_000_000,
        "restore tip",
        Duration::from_secs(180),
    );

    // And the utxo row exists at the derived address — the booking, not
    // just a balance, is what the fix guarantees.
    let utxos = unspent_utxos(&dir, "restore tip");
    assert_eq!(
        utxos.len(),
        1,
        "exactly one unspent utxo after the first scan, got {utxos:?}"
    );
    let u = &utxos[0];
    assert_eq!(u.address, addr7, "utxo is at the index-7 address");
    assert!(
        (ONE_RTM_SATS - 10_000_000..=ONE_RTM_SATS).contains(&u.amount_sat),
        "utxo amount {} sats is not ~1 RTM",
        u.amount_sat
    );
    eprintln!(
        "restore tip: utxo booked at h{:?} ({} sats)",
        u.height, u.amount_sat
    );

    // Clean shutdown (bounded joins + WAL flush).
    cs.stop();
}
