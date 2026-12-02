//! Live onboarding E2E (P5-A2-E): the onboarding flows against a real regtest
//! core (the P5-T1 harness), so they see the chain — not just vault-side
//! success:
//!
//!   1. Create a wallet through the UI (name → password → words → verify 3
//!      words → Home), then — after an app-restart on the same data dir —
//!      fund it from the faucet (the payment is mined with `mine-tx` and
//!      chainlocked) and watch the CONFIRMED balance land on Home (the
//!      wallet syncs P2P to a harness node through the `connect` endpoint
//!      list — the config this card adds).
//!   2. Restore the SAME words in a fresh data dir and see the SAME balance.
//!   3. Import a WIF (its coin is funded by the harness) and see its coin.
//!
//! The restart between each onboarding flow and its balance check mirrors a
//! real first-use session (create → close → reopen → fund). (The original
//! reason — a wallet born mid-run stayed unscanned until the next start —
//! is fixed in main by P5-A0-F2's appear-rescan; the restart stays because
//! phases 2/3 need their own fresh data dirs.)
//!
//! Self-managing (card decision 3): brings the harness up, runs, and takes it
//! down again — also on failure (the `HarnessDown` guard). If the harness
//! cannot be brought up, it prints an `E2E-SKIP:` marker and passes: G0 allows
//! a skip (the marker is informational) but G1 fails on any marker (P5-T1).
//!
//! One `Core` per process (the runtime slot is global). P5-A0-F2's appear-
//! rescan lets one process host its phases' Cores SEQUENTIALLY — each start
//! after the previous stopped — and still run its startup scan, so the three
//! phases now run IN-PROCESS (verified live with all three: six sequential
//! Cores, P6-W11); the per-phase child wrapper is retired. The test brings
//! the harness up, runs the three phases in order, and takes the harness down
//! (card decision 3). Each phase mirrors `main.rs` exactly: `LiveDriver::start`
//! (with the harness `connect` list read from `regtest-env.json`), then
//! `driver.spawn_startup()` (the SPV startup thread — header sync + scan;
//! without it sync stays `Idle`) and `driver.spawn_pump(5s)` (the steady-state
//! rounds), then `CoreHandle::new` — twice per phase: once for the UI
//! onboarding flow, once for the balance check after the in-process restart.
//!
//! Each phase also pumps the driver's events the way `main.rs` does: an
//! `events::spawn_pump` on `handle.subscribe()` (re-spawned after every
//! restart, because the old bus dies with the old `Core`) feeds `UiFlush`es
//! over a channel that the wait loops drain into `AppVm::handle_flush` —
//! without that the `Home` global never sees the live balance. Each pump
//! also posts one initial snapshot through the same channel on start
//! (mirrors `main.rs`'s post-spawn flush, P5-A2-E): state booked before the
//! pump subscribed never replays, so without it Home would start at zero.

#![allow(clippy::expect_used, clippy::unwrap_used)]

/// P6-V42 (finding 070 item 5): an early return's marker goes straight to
/// stderr, past libtest's output capture, so a plain `cargo test` shows what
/// did not run (`eprintln!` output of a passing test is swallowed). The gates
/// run `--nocapture` and see the same line either way.
macro_rules! early_return {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), $($arg)*);
    }};
}

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::rc::Rc;
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use i_slint_backend_testing::{ElementHandle, init_no_event_loop};
use rl_core::api::CoreConfig;
use rl_core::driver::LiveDriver;
use rl_core::{Address, Chain, Params};
use rl_gui::core_handle::CoreHandle;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::ComponentHandle;
use slint::platform::{Key, PointerEventButton, WindowEvent};

// P6-X54: the shared `support::input::clear_toasts_over` (a toast chip over a
// control takes its click, and headless a toast never times out). The rest of
// the module stays unused in this binary, hence the module-scoped allow.
#[allow(dead_code)]
mod support;
use support::input::clear_toasts_over;

/// The vault password shared by every wallet this test makes (a test constant,
/// never printed — closed lane).
const PASSWORD: &str = "Gu7$hYp2!kMz";
/// Funding amount (RTM, decimal string for the `fund` verb) for the create and
/// restore phases (same wallet → same balance).
const FUND_CREATE_RTM: f64 = 10.0;
/// Funding amount for the imported WIF (a different wallet → a different coin).
const FUND_WIF_RTM: f64 = 5.0;
/// A valid regtest WIF (compressed, 32-byte key) imported by the import phase.
/// It is the node-generated regtest vector `test-vectors/keys/regtest_derivation.json`
/// (prefix 0xEF = regtest; `wif_parse` accepts it for `Params::REGTEST`) — the
/// harness funds its address, and the import sees that coin. Not a real secret.
const WIF: &str = "cULFYc9826jQykL2hM4QhuSfcEgjn4WBL1VBURBtEJhTbWiF3dAU";
/// How long a live balance may take to converge (header sync + the IS-locked
/// funding tx). Generous: a cold SPV sync of the regtest chain plus a settle.
const BALANCE_WAIT: Duration = Duration::from_secs(240);
/// The faucet's `fund <addr> <amt>` takes RTM as a decimal string.
fn rtm_amount(rtm: f64) -> String {
    format!("{rtm}")
}

// ---------------------------------------------------------------------------
// harness plumbing

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from("."))
}

/// `cargo xtask regtest <verb…>` from the repo root.
fn xtask_regtest(verb: &str, extra: &[&str]) -> Output {
    let mut args = vec!["run", "-q", "-p", "xtask", "--", "regtest", verb];
    args.extend_from_slice(extra);
    Command::new("cargo")
        .args(&args)
        .current_dir(repo_root())
        .output()
        .unwrap_or_else(|e| panic!("spawn cargo xtask regtest {verb}: {e}"))
}

/// The env json `regtest up` writes (faucet + nodes + ports).
fn env_path() -> PathBuf {
    repo_root().join("tools/regtest/regtest-env.json")
}

/// Bring the harness up (idempotent: `up` tears down any existing env first)
/// and return the node P2P ports (the GUI's `connect` list). `None` → the
/// harness could not come up; the caller prints `E2E-SKIP:` and returns.
fn bring_up() -> Option<Vec<(String, u16)>> {
    let up = xtask_regtest("up", &[]);
    if !up.status.success() {
        early_return!(
            "E2E-SKIP: regtest harness did not come up\n--- stderr tail ---\n{}",
            tail(&up.stderr, 12)
        );
        return None;
    }
    match read_p2p_ports() {
        Ok(ports) if !ports.is_empty() => Some(ports),
        other => {
            let msg = match other {
                Err(e) => e,
                Ok(_) => "regtest env json lists no node P2P ports".to_string(),
            };
            early_return!("E2E-SKIP: {msg}");
            let _ = xtask_regtest("down", &[]);
            None
        }
    }
}

/// Parse the `"p2p_port": <n>` values (in order) out of the env json without a
/// JSON dependency (rl-gui's deps are closed). The value is always a bare
/// integer in the harness schema.
fn read_p2p_ports() -> Result<Vec<(String, u16)>, String> {
    let raw = std::fs::read_to_string(env_path()).map_err(|e| {
        format!(
            "no regtest env ({:?}): {e} — run `cargo xtask regtest up`",
            env_path()
        )
    })?;
    let mut ports = Vec::new();
    let mut rest = raw.as_str();
    while let Some(i) = rest.find("\"p2p_port\"") {
        let after = &rest[i + "\"p2p_port\"".len()..];
        let digits_start = after
            .find(|c: char| c.is_ascii_digit())
            .ok_or_else(|| "no digit after \"p2p_port\"".to_string())?;
        let digits = &after[digits_start..];
        let len = digits.chars().take_while(|c| c.is_ascii_digit()).count();
        let n: u16 = digits[..len]
            .parse()
            .map_err(|_| format!("p2p_port not a u16: {}", &digits[..len]))?;
        ports.push(("127.0.0.1".to_string(), n));
        rest = &digits[len..];
    }
    Ok(ports)
}

fn tail(bytes: &[u8], lines: usize) -> String {
    let s = String::from_utf8_lossy(bytes).into_owned();
    let mut v: Vec<&str> = s.lines().rev().take(lines).collect();
    v.reverse();
    v.join("\n")
}

/// Takes the harness down when dropped — covers both normal return and a
/// mid-test panic (card decision 3: down at the end, also on failure).
struct HarnessDown;
impl Drop for HarnessDown {
    fn drop(&mut self) {
        let out = xtask_regtest("down", &[]);
        if !out.status.success() {
            eprintln!(
                "warning: regtest down did not succeed:\n{}",
                tail(&out.stderr, 8)
            );
        }
    }
}

// ---------------------------------------------------------------------------
// small helpers

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let p = std::env::temp_dir().join(format!("rl-gui-live-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&p).unwrap_or_else(|e| panic!("test temp dir: {e}"));
    p
}

fn regtest_cfg(data_dir: PathBuf) -> CoreConfig {
    CoreConfig {
        data_dir,
        network: Chain::Regtest,
        peer_limit: 4,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: Vec::new(),
        paranoid: false,
    }
}

/// One phase's event pump: a channel receiving the pump's `UiFlush`es
/// (mirrors `main.rs`: `events::spawn_pump` on `handle.subscribe()`, lag
/// recovery re-reading the snapshot through the handle). The app's UI thread
/// drains this channel on a 200 ms tick; here the wait loops drain it
/// directly. A new pump is required after every `CoreHandle::restart` (the
/// old bus dies with the old `Core`); each pump thread self-terminates when
/// its bus closes (the pump loop returns on `Closed`) — the last phase's runs
/// until process exit.
struct Pumped {
    rx: mpsc::Receiver<rl_gui::events::UiFlush>,
}

impl Pumped {
    /// Spawn the pump on the handle's current event bus.
    fn start(handle: &CoreHandle) -> Self {
        let (tx, rx) = mpsc::channel::<rl_gui::events::UiFlush>();
        let pump_handle = handle.clone();
        let lag_tx = tx.clone();
        let init_tx = tx.clone(); // the initial snapshot (below) posts through it
        let deliver_tx = tx;
        let pump = rl_gui::events::spawn_pump(
            handle.subscribe(),
            move || {
                let h = pump_handle.clone();
                let tx = lag_tx.clone();
                h.snapshot(move |res| match res {
                    Ok(snap) => {
                        let flush = rl_gui::events::snapshot_to_flush(snap);
                        let _ = tx.send(flush);
                    }
                    Err(e) => eprintln!("event pump: lag recovery snapshot failed: {e}"),
                });
            },
            move |flush: rl_gui::events::UiFlush| {
                if deliver_tx.send(flush).is_err() {
                    eprintln!("event pump: the UI flush receiver is gone");
                }
            },
        );
        if let Err(e) = pump {
            panic!("spawn the event pump: {e}");
        }
        // Mirror main.rs (P5-A2-E): one initial snapshot through the same
        // channel — state booked before the pump subscribed never replays
        // (the bus has no history), so without it Home would start at zero
        // and stay there until the next live event.
        let init_handle = handle.clone();
        init_handle.snapshot(move |res| match res {
            Ok(snap) => {
                let _ = init_tx.send(rl_gui::events::snapshot_to_flush(snap));
            }
            Err(e) => eprintln!("event pump: initial snapshot failed: {e}"),
        });
        Self { rx }
    }
    /// Apply every pending flush to the VM (what the app's 200 ms tick does),
    /// so the `Home` global sees the live balance.
    fn drain(&self, vm: &Mutex<AppVm>) {
        while let Ok(flush) = self.rx.try_recv() {
            let mut v = vm.lock().expect("vm lock");
            v.handle_flush(&flush);
        }
    }
}

/// Drain the VM's pending `Core` results (and the pump's flushes) until
/// `pred` holds (or the deadline), sleeping `tick` between drains. Each
/// iteration also advances one Slint evaluation pass (`mock_elapsed_time`):
/// a `set_accessible_value` updates the bound value synchronously, but its
/// `changed value` handler runs only on the next evaluation — without this,
/// a field edit made just before the wait never reaches the VM (the
/// headless restore test's `flush`, P5-A2-1).
fn pump_until_tick(
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    deadline: Duration,
    tick: Duration,
    pred: impl Fn(&AppVm) -> bool,
) {
    let end = Instant::now() + deadline;
    loop {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
        pump.drain(vm);
        let mut v = vm.lock().expect("vm lock");
        let done = pred(&v);
        let _ = v.pump_results();
        drop(v);
        if done {
            return;
        }
        if Instant::now() >= end {
            panic!(
                "pump_until: the expected state was not reached within {:?}",
                deadline
            );
        }
        std::thread::sleep(tick);
    }
}

/// The normal drain cadence (50 ms).
fn pump_until(
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    deadline: Duration,
    pred: impl Fn(&AppVm) -> bool,
) {
    pump_until_tick(vm, pump, deadline, Duration::from_millis(50), pred)
}

fn key(app: &Rc<rl_gui::App>, k: Key) {
    app.window()
        .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
}

/// The available balance in RTM shown on Home (`available-text`, e.g. "10 RTM").
fn home_rtm(app: &Rc<rl_gui::App>) -> f64 {
    let t = app.global::<rl_gui::Home>().get_available_text();
    let num = t.as_str().split_whitespace().next().unwrap_or("0");
    num.parse::<f64>().unwrap_or(0.0)
}

/// A one-shot `Core` snapshot (blocks on the callback), for the timeout
/// diagnostic: shows whether the wallet itself saw the coin.
fn blocking_snapshot(handle: &CoreHandle) -> String {
    let (tx, rx) = mpsc::channel::<Result<rl_core::api::Snapshot, rl_core::api::CoreError>>();
    handle.snapshot(move |r| {
        let _ = tx.send(r);
    });
    match rx.recv() {
        Ok(Ok(s)) => format!(
            "sync={:?} h{}/{} peers={} bal(c/u/l)={}/{}/{}",
            s.sync.phase,
            s.sync.height,
            s.sync.target_height,
            s.sync.peers,
            s.balances.confirmed_sats,
            s.balances.unconfirmed_sats,
            s.balances.future_locked_sats,
        ),
        Ok(Err(e)) => format!("snapshot error: {e}"),
        Err(_) => "snapshot channel closed".to_string(),
    }
}

/// A timestamped lifecycle marker for the run log.
fn mark(msg: &str) {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    eprintln!("[{t:.1}] {msg}");
}

/// Wait until the Core's SPV side is steady (before the UI runs, or — for a
/// restart core — before funding/watching). Core's startup sequence reads
/// `wallet.watch()` exactly once; if the wallet file appears while (or just
/// before) that scan runs, the startup scan scans the fresh wallet — but the
/// runtime's ledger handle is built before the wallet file exists, so it is
/// `None`: every tx that scan delivers is silently dropped (never booked),
/// while its resume point (`scanned_height`) IS persisted. The Core started
/// after the restart then considers the chain fully scanned and never credits
/// the coin (phase 2: the restore wallet's 1..171 scan ran under core#1's
/// dead ledger; core#2 resumed at 171 and stayed 0/0/0 forever). Waiting here
/// means core#1's scan phase skips cleanly (empty watch → no resume point
/// persisted) and its pump stays inert (empty last_watch → no scan/mempool
/// work), so it cannot pollute the wallet file the UI flow creates right
/// after.
fn wait_steady_before_ui(handle: &CoreHandle, label: &str) {
    let end = Instant::now() + Duration::from_secs(60);
    while Instant::now() < end {
        if blocking_snapshot(handle).contains("sync=SteadyState") {
            mark(&format!("{label}: steady before UI"));
            return;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    panic!(
        "{label}: no steady state within 60s (snapshot: {})",
        blocking_snapshot(handle)
    );
}

/// A one-shot snapshot read (blocks on the callback).
fn snapshot_once(handle: &CoreHandle) -> rl_core::api::Snapshot {
    let (tx, rx) = mpsc::channel::<Result<rl_core::api::Snapshot, rl_core::api::CoreError>>();
    handle.snapshot(move |r| {
        let _ = tx.send(r);
    });
    match rx.recv() {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => panic!("snapshot: {e}"),
        Err(_) => panic!("snapshot channel closed"),
    }
}

/// The wallet's CONFIRMED balance (sats) from a one-shot snapshot. Home's
/// available text counts mempool coins too — but a coin still in the mempool
/// is invisible to a wallet that starts LATER (the restore phase), so every
/// phase waits for its coin to be confirmed on chain, not merely relayed.
fn confirmed_sats(handle: &CoreHandle) -> u64 {
    snapshot_once(handle).balances.confirmed_sats
}

/// Pump until Home shows at least `rtm` RTM available AND the Core reports
/// that many confirmed sats (the coin landed in a block and synced). Reads
/// the Slint `Home` global, which the VM fills from each pump flush
/// (drained on every pass of the wait loop). A coin booked before this VM
/// existed is still visible: `Pumped::start` posts one initial snapshot
/// through the same channel (mirrors `main.rs`, P5-A2-E), so the first
/// drain already carries the current balance.
fn wait_home_confirmed(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    handle: &CoreHandle,
    rtm: f64,
    deadline: Duration,
) {
    let target = (rtm * 1e8).round() as u64;
    let end = Instant::now() + deadline;
    loop {
        pump.drain(vm);
        {
            let mut v = vm.lock().expect("vm lock");
            let _ = v.pump_results();
        }
        let got = home_rtm(app);
        let conf = confirmed_sats(handle);
        if got >= rtm - 1e-6 && conf >= target {
            return;
        }
        if Instant::now() >= end {
            panic!(
                "wait_home_confirmed: Home showed {got} RTM (< {rtm}) or \
                 confirmed sats {conf} (< {target}) within {:?}; \
                 home-text={:?} core-snapshot={}",
                deadline,
                app.global::<rl_gui::Home>().get_available_text(),
                blocking_snapshot(handle),
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// P6-X54: this file's raw click on the control with this label, any toast
/// chip over it clicked away first. Not `support::input::user_click`: its
/// actionable assert runs before the click, while the `changed value`
/// handlers that enable these buttons (P6-V20: Create once Core's rule
/// passes) run only on the next pass — the raw click's own mock time bump
/// between press and release is that pass.
fn click_clear(app: &rl_gui::App, label: &str) {
    let el = ElementHandle::find_by_accessible_label(app, label)
        .next()
        .unwrap_or_else(|| panic!("no element with accessible label {label:?}"));
    clear_toasts_over(app, &el, label);
    el.mock_single_click(PointerEventButton::Left);
}

/// Build a fresh `App` + `AppVm` on `screen`, wired, started.
fn fresh_app(handle: &CoreHandle, screen: Screen) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        Some(handle.clone()),
        Duration::from_secs(3600),
        screen,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        // As main.rs does: the import form reads a key for this chain (P6-X135).
        v.set_gui_settings(Chain::Regtest, true);
        v.start();
    }
    vm::wire(&app, &vm);
    (app, vm)
}

/// A fresh `Core` on `dir` (takes the process's runtime slot), with the
/// driver's startup + steady-state pump threads spawned exactly as
/// `main.rs` does. Returns the handle.
fn start_core(dir: PathBuf, connect: Vec<(String, u16)>) -> CoreHandle {
    mark("start_core begin");
    let (core, driver) = LiveDriver::start(regtest_cfg(dir), Some(connect))
        .unwrap_or_else(|e| panic!("LiveDriver start: {e}"));
    driver.spawn_startup();
    driver.spawn_pump(Duration::from_secs(5));
    let h = CoreHandle::new(core, driver).unwrap_or_else(|e| panic!("handle build: {e}"));
    mark("start_core done");
    h
}

/// A fresh receive address from the current `Core` (blocks on the callback).
fn receive_address(handle: &CoreHandle) -> Address {
    let (tx, rx) = mpsc::channel::<Result<Address, rl_core::api::CoreError>>();
    handle.receive_address(None, move |r| {
        let _ = tx.send(r);
    });
    rx.recv()
        .unwrap_or_else(|e| panic!("receive_address channel closed: {e}"))
        .unwrap_or_else(|e| panic!("receive_address: {e}"))
}

/// Unlock the vault with the onboarding password — the same call the lock
/// screen's VM makes (`vm/mod.rs` `request_unlock`: `rt.block_on(core.unlock)`).
/// A WIF-imported wallet keeps its key only in the ENCRYPTED vault (no
/// `keys`-table xpub), so a Core restarted onto that dir must unlock before
/// `receive_address` has an address source — HD/xpub wallets derive while
/// locked; imported keys materialize only on unlock.
fn unlock(handle: &CoreHandle) {
    let (tx, rx) = mpsc::channel::<Result<(), rl_core::api::CoreError>>();
    handle.call(
        move |core, rt| {
            rt.block_on(core.unlock(rl_core::api::SecretString::new(PASSWORD.to_string())))
        },
        // `call` wraps the Core API result in a transport result (the
        // catch_unwind shape); flatten — the outer error wins (the same
        // `flatten_result` the VM uses for its unlock round-trip).
        move |r: Result<Result<(), rl_core::api::CoreError>, rl_core::api::CoreError>| {
            let _ = tx.send(r.and_then(|inner| inner));
        },
    );
    match rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(e)) => panic!("unlock: {e}"),
        Err(_) => panic!("unlock channel closed"),
    }
}

/// Fund `addr` (RTM, decimal string for the `fund` verb) from the harness
/// faucet and mine the payment into a block with `mine-tx` — NOT a plain
/// `mine`: the faucet's IS lock can lag, and `IsTxSafeForMining` silently
/// drops an unlocked tx from the block, leaving the coin in the mempool where
/// a wallet that starts later (the restore phase) never sees it. `mine-tx`
/// waits for the lock, mines, retries through the 3 s / 601 s fallback paths
/// and dies if the tx is still unmined. Then settle the ChainLock up to the
/// tip so the coin is final (confirmed on Home). Returns the funded txid.
fn fund_and_settle(addr: &str, rtm: f64) -> String {
    let amt = rtm_amount(rtm);
    let out = xtask_regtest("fund", &[addr, &amt]);
    if !out.status.success() {
        panic!(
            "regtest fund {addr} {amt} failed:\n{}",
            tail(&out.stderr, 10)
        );
    }
    let txid = fund_txid(&out.stdout);
    let out = xtask_regtest("mine-tx", &[&txid]);
    if !out.status.success() {
        panic!(
            "regtest mine-tx {txid} failed:\n{}{}",
            tail(&out.stdout, 10),
            tail(&out.stderr, 10)
        );
    }
    let out = xtask_regtest("settle", &[]);
    if !out.status.success() {
        panic!("regtest settle failed:\n{}", tail(&out.stderr, 10));
    }
    txid
}

/// The `txid=<hex>` the `fund` verb prints (`fund ok txid=… instantlock=…`).
fn fund_txid(stdout: &[u8]) -> String {
    let s = String::from_utf8_lossy(stdout).into_owned();
    for line in s.lines() {
        if let Some(i) = line.find("txid=") {
            let hex = &line[i + "txid=".len()..];
            let len = hex.chars().take_while(|c| c.is_ascii_hexdigit()).count();
            if len > 0 {
                return hex[..len].to_string();
            }
        }
    }
    panic!("no txid in the fund output:\n{}", tail(s.as_bytes(), 5));
}

// ---------------------------------------------------------------------------
// phases

/// Fill name / vault password / confirm from the onboarding form.
fn fill_id_fields(app: &Rc<rl_gui::App>, name: &str) {
    ElementHandle::find_by_accessible_label(app.as_ref(), "Wallet name")
        .next()
        .expect("the name field")
        .set_accessible_value(name);
    ElementHandle::find_by_accessible_label(app.as_ref(), "Vault password")
        .next()
        .expect("the password field")
        .set_accessible_value(PASSWORD);
    ElementHandle::find_by_accessible_label(app.as_ref(), "Repeat the password")
        .next()
        .expect("the confirm field")
        .set_accessible_value(PASSWORD);
}

/// Phase 1: create a wallet through the UI, fund it, and see the balance on
/// Home. Returns the created words (re-used by the restore phase).
fn phase_create(handle: &CoreHandle) -> Vec<String> {
    let (app, vm) = fresh_app(handle, Screen::OnboardingCreate);
    let pump = Pumped::start(handle);

    // Tab to the name field (the testing backend lands no initial focus).
    for _ in 0..16 {
        if app.get_onboarding_name_focused() {
            break;
        }
        key(&app, Key::Tab);
    }
    assert!(
        app.get_onboarding_name_focused(),
        "Tab lands in the name field"
    );
    fill_id_fields(&app, "live-create");
    click_clear(&app, "Create wallet");

    // The result lands on the words step (a vault op, no node needed yet).
    pump_until(&vm, &pump, Duration::from_secs(60), |v| {
        !v.onboarding_create().create_in_flight()
    });
    let words = {
        let v = vm.lock().expect("vm lock");
        assert_eq!(
            v.onboarding_create().step(),
            rl_gui::vm::onboarding_create::Step::Words
        );
        assert!(v.onboarding_create().created());
        v.onboarding_create().words()
    };
    assert!(
        words.len() == 12 || words.len() == 24,
        "a BIP39 mnemonic has 12 or 24 words, got {}",
        words.len()
    );

    // "I wrote them down" → verify the 3 named positions with the RIGHT words
    // → the route goes Home.
    click_clear(&app, "I wrote them down");
    pump_until(&vm, &pump, Duration::from_secs(30), |v| {
        v.onboarding_create().step() == rl_gui::vm::onboarding_create::Step::Verify
    });
    {
        let v = vm.lock().expect("vm lock");
        let labels = v.onboarding_create().verify_labels();
        let positions = v.onboarding_create().verify_positions();
        for (i, label) in labels.iter().enumerate() {
            ElementHandle::find_by_accessible_label(app.as_ref(), label)
                .next()
                .unwrap_or_else(|| panic!("verify field {i} ({label})"))
                .set_accessible_value(&words[positions[i]]);
        }
    }
    click_clear(&app, "Verify");
    pump_until(&vm, &pump, Duration::from_secs(60), |v| {
        v.route() == Screen::OnboardingServices
    });

    // The wallet now lives in the phase's data dir; the coin is funded and
    // watched on Home after the app-restart in the test body (see the
    // module docs for why the restart is required).
    words
}

/// Phase 2: restore the SAME words in a fresh data dir and see the SAME
/// balance (the coins were funded to this wallet's address, so the restored
/// copy — same keys — sees them after it syncs).
fn phase_restore(handle: &CoreHandle, words: Vec<String>) {
    let (app, vm) = fresh_app(handle, Screen::OnboardingRestore);
    let pump = Pumped::start(handle);

    // The "Restore wallet" button sits below the Flickable's fold in the
    // default minimum-size test window, where the testing backend reports
    // it as clipped; give the window room for the whole form so every
    // element in the flow stays reachable without scrolling (phase_import
    // resizes the same way).
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    for _ in 0..8 {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
    }

    fill_id_fields(&app, "live-restore");
    // Core's default mnemonic is 24 words (`CMnemonic::Generate(256)` — spec
    // 13) while the form defaults to "12 words". The count toggle must match
    // the typed count or `check_words` never fires (words_ok stays false).
    if words.len() == 24 {
        click_clear(&app, "24 words");
    }
    ElementHandle::find_by_accessible_label(app.as_ref(), "Your 12 or 24 words")
        .next()
        .expect("the words field")
        .set_accessible_value(words.join(" "));
    // The phrase must validate before the button is meaningful.
    pump_until(&vm, &pump, Duration::from_secs(60), |v| {
        v.onboarding_restore().words_ok()
    });

    // Birthday "I don't know" (default) = full history; mode Private = P2P
    // only — exactly what a live sync needs. P6-X63b: Fast is the default
    // now (the owner, 11-27), so the test picks Private through its card.
    click_clear(&app, "Private");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
    assert_eq!(
        app.global::<rl_gui::OnboardingRestore>().get_mode_sel(),
        0,
        "the Private card is picked"
    );
    click_clear(&app, "Restore wallet");

    // Restored → the route goes to the services screen (P5-FX-002a item 5).
    // The SAME balance as phase 1 is watched on Home after the app-restart
    // in the test body.
    pump_until(&vm, &pump, Duration::from_secs(120), |v| {
        v.route() == Screen::OnboardingServices
    });
}

/// P6-X63b-f1: an Electrum server that accepts the TCP connection but never
/// answers — a SILENT local port on 127.0.0.1:50002 (the TLS-classified
/// port, `spv::electrum_endpoint`), whose listener is kept open for the
/// process. The TLS handshake never completes, so the attempt runs out its
/// share of the connect budget (`ELECTRUM_CONNECT_BUDGET`, 10 s) and the
/// startup's Scan phase reports `Unreachable` — ~10 s after it starts, well
/// after the UI's pump is subscribed, and the fallback line reaches the
/// screen long before the P2P scan settles and the settle flush moves the
/// route. Two details that would break the scenario: a CLOSED port is
/// refused in ~4 ms, which raced the pump's subscription on loaded machines
/// (the nudge arrived before it subscribed; the fallback context reached
/// the VM only in the settle flush; the plain line never drew — the
/// land-run red, 11-28); and a silent port OTHER than 50002 is plain TCP,
/// which connects at once and then fails mid-exchange (`Failed`, not
/// `Unreachable`) — the GUI takes a different path.
///
/// The bind retries every 2 s for up to 10 min: several lanes gate rl-gui
/// at once on this box (three GPU workers plus the land lanes) and each
/// live run needs this same fixed port, so a second bind would otherwise
/// panic and flake the test for everyone — the retry serialises the
/// overlapping runs (Claude 11-28). The listener is held by the returned
/// guard, so it is closed when the guard drops at the phase's end instead
/// of being parked in a process-wide static (which held it for the whole
/// process and flaked concurrent rl-gui gates).
fn silent_electrum_server() -> SilentElectrum {
    let addr = "127.0.0.1:50002";
    for _ in 0..300 {
        match std::net::TcpListener::bind(addr) {
            Ok(l) => {
                return SilentElectrum {
                    addr: addr.to_string(),
                    _listener: l,
                };
            }
            Err(_) => std::thread::sleep(Duration::from_secs(2)),
        }
    }
    panic!("bind {addr} (a silent Electrum port): still in use after 10 min")
}

/// Keeps the silent listener open while the fast-import phase runs; the
/// field is never read — dropping the guard is what closes the port.
struct SilentElectrum {
    /// The endpoint the phase advertises as an Electrum server.
    addr: String,
    /// Never read: accepting the TCP connection but never answering is what
    /// makes the attempt burn its 10 s connect budget.
    _listener: std::net::TcpListener,
}

/// Phase 3: import a WIF (whose coin the harness funds) and see its coin.
///
/// P6-X63b: the import is FAST (the default) and its Electrum servers can't
/// be reached (a silent local port; Settings → Enable Electrum off, as the
/// startup config below says): the Core restarts with the fast path on, the
/// wallet is created BEFORE the new startup runs, the startup's Scan phase
/// tries the servers (the only place the fast path runs — proof the import
/// was routed there, not through the pump's appear path), finds none once
/// the 10 s connect budget elapses, and the P2P scan runs instead with the
/// plain line on screen.
fn phase_import(handle: &CoreHandle, dir: &Path) {
    let (app, vm) = fresh_app(handle, Screen::OnboardingImport);
    let pump = Pumped::start(handle);
    // The silent server's guard lives for the whole phase (dropped at its
    // end): the fast attempt needs the port open for its 10 s connect
    // budget, and the guard frees the port for the next test behind it.
    let silent = silent_electrum_server();
    {
        let mut base = regtest_cfg(dir.to_path_buf());
        base.electrum_servers = vec![silent.addr.clone()];
        assert!(!base.electrum_enabled, "the setting stays off");
        vm.lock().expect("vm lock").set_base_config(base);
    }

    // The "Import wallet" button sits below the Flickable's fold in the
    // default 480x693 test window, where the testing backend reports it as
    // clipped; give the window room for the whole form so every element in
    // the flow stays reachable without scrolling (the headless import test
    // resizes the same way). P6-X63b: the mode cards made it taller.
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 1100.0,
        }));
    for _ in 0..8 {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
    }

    // P6-X165: the source cards left the form (each type has its own page,
    // entered through the chooser) — pick the WIF source in the VM (the
    // chooser's row pushes `import_selected`), fill the form, import (Fast
    // preselected).
    assert_eq!(
        app.global::<rl_gui::OnboardingImport>().get_mode_sel(),
        1,
        "Fast is preselected on the import screen (P6-X63b)"
    );
    vm.lock()
        .expect("vm lock")
        .onboarding_import_mut()
        .source_selected(1);
    fill_id_fields(&app, "live-import");
    ElementHandle::find_by_accessible_label(app.as_ref(), "WIF private key")
        .next()
        .expect("the WIF field")
        .set_accessible_value(WIF);
    click_clear(&app, "Import wallet");

    // The Fast import restarts the Core and creates the wallet on the new
    // one before its startup runs. P6-X63b-f1: observe the result on a tight
    // tick so the new pump subscribes right after the restart — with a fast
    // refusal (a closed port) the Unreachable nudge can follow the result by
    // only a few ms and would be lost to a subscription lag (the land-run
    // red, 11-28). With the silent server below the budget elapses ~10 s
    // later, but subscribing early keeps the test honest either way.
    pump_until_tick(
        &vm,
        &pump,
        Duration::from_secs(90),
        Duration::from_millis(1),
        |v| !v.onboarding_import().import_in_flight(),
    );
    {
        let v = vm.lock().expect("vm lock");
        assert!(
            v.onboarding_import().created(),
            "the Fast import landed: {:?}",
            v.onboarding_import().error()
        );
    }
    let imported_at = Instant::now();
    // The restart replaced the event bus: a new pump (as main.rs rewires).
    let pump = Pumped::start(handle);
    // The startup's fast attempt finds no server; the P2P scan runs and the
    // plain line shows while the import screen is up; the scan settles and
    // the route moves on (services, decision 2).
    let saw_line = std::cell::Cell::new(false);
    let asking_at = std::cell::Cell::new(None::<Instant>);
    let unreachable_after = std::cell::Cell::new(None::<Duration>);
    // 10 ms drain (not the 50 ms default): the plain line draws within one
    // flush of the Unreachable nudge and stays until the settle flush moves
    // the route — sample the window densely instead of betting on the
    // default cadence.
    pump_until_tick(
        &vm,
        &pump,
        Duration::from_secs(180),
        Duration::from_millis(10),
        |v| {
            let status = rl_core::spv::spv_fast_restore_status();
            if asking_at.get().is_none() && status.is_some() {
                asking_at.set(Some(Instant::now()));
            }
            if unreachable_after.get().is_none()
                && status == Some(rl_core::spv::FastRestoreStatus::Unreachable)
            {
                unreachable_after.set(asking_at.get().map(|t| t.elapsed()));
            }
            if v.route() == Screen::OnboardingImport {
                let shown = ElementHandle::find_by_accessible_label(app.as_ref(), "Fallback note")
                    .next()
                    .and_then(|e| e.accessible_value())
                    .map(|s| s.to_string());
                if shown.as_deref() == Some(rl_gui::vm::scan_steps::FALLBACK_LINE)
                    && !saw_line.get()
                {
                    saw_line.set(true);
                    mark(&format!(
                        "phase3: fallback line on screen (+{:?})",
                        imported_at.elapsed()
                    ));
                }
            }
            v.route() == Screen::OnboardingServices
        },
    );
    mark(&format!(
        "phase3 fast import: unreachable after {:?}, line seen {}",
        unreachable_after.get(),
        saw_line.get()
    ));
    assert_eq!(
        rl_core::spv::spv_fast_restore_status(),
        Some(rl_core::spv::FastRestoreStatus::Unreachable),
        "the startup Scan phase ran the fast path and found no server"
    );
    assert!(
        vm.lock()
            .expect("vm lock")
            .onboarding_import()
            .fell_back_unreachable(),
        "the import screen took the fallback"
    );
    assert!(
        saw_line.get(),
        "the plain fallback line showed on the import screen"
    );
    // Brief X63-BRIEF (P6-X63b): "unreachable servers … mean P2P starts within
    // the bound". The connect budget is 10 s (ELECTRUM_CONNECT_BUDGET) and
    // starts at the Scan phase; 30 s is a generous ceiling. The clock starts
    // there too: before it the startup may wait for a slow ChainLock answer
    // (20 s in one gate run), which is not this bound's business.
    assert!(
        unreachable_after
            .get()
            .is_some_and(|t| t < Duration::from_secs(30)),
        "P2P started within the bound (unreachable after {:?})",
        unreachable_after.get()
    );

    // No extra address derivation needed before the restart: the import
    // flow itself persists the imported address row (`persist_imported_addresses`
    // with the WIF key), so the restart Core's scan has the `addresses` row
    // the ledger's relevance gate needs to book the funded coin.
}

/// A fresh Home UI on `handle` plus the event pump. Funds `rtm` RTM to the
/// wallet's receive address (the faucet, mined with `mine-tx` and chainlocked)
/// and waits for it to land on Home as the CONFIRMED balance.
fn fund_and_watch(handle: &CoreHandle, rtm: f64) {
    let (app, vm) = fresh_app(handle, Screen::Home);
    let pump = Pumped::start(handle);
    let addr = receive_address(handle);
    let _ = fund_and_settle(&addr.display(&Params::REGTEST), rtm);
    wait_home_confirmed(&app, &vm, &pump, handle, rtm, BALANCE_WAIT);
    assert!(
        home_rtm(&app) >= rtm - 1e-6,
        "Home shows the funded {rtm} RTM"
    );
}

/// A fresh Home UI on `handle` plus the event pump. Waits for the wallet's
/// already-on-chain coins to land on Home as the CONFIRMED balance (phase 2:
/// the SAME balance as phase 1 — same words, same keys; the coin was mined in
/// phase 1, so the on-chain scan must find it).
fn watch_balance(handle: &CoreHandle, min: f64) {
    let (app, vm) = fresh_app(handle, Screen::Home);
    let pump = Pumped::start(handle);
    wait_home_confirmed(&app, &vm, &pump, handle, min, BALANCE_WAIT);
    assert!(
        home_rtm(&app) >= min - 1e-6,
        "Home shows the same {min} RTM"
    );
}

#[test]
fn onboarding_live_create_restore_import() {
    init_no_event_loop();

    // Bring the harness up (decision 3: down at the end / on any panic), run
    // the three phases in order IN-PROCESS, then take it down. P5-A0-F2's
    // appear-rescan lets one process host the phases' sequential Cores (each
    // start after the previous stopped), so the per-phase child wrapper is
    // retired (P6-W11). Decision 2: no harness → the marker, then pass (G0
    // allows, G1 fails).
    let connect = match bring_up() {
        Some(ports) => ports,
        None => return,
    };
    let _guard = HarnessDown;

    // The created words travel between phase 1 and phase 2 through a 0600
    // temp file (the app's own dump-wallet lane writes the same kind of
    // file); the test deletes it. Never printed.
    let words_file = temp_dir("words").join("mnemonic.txt");
    run_phase(1, "live-create", &words_file);
    run_phase(2, "live-restore", &words_file);
    run_phase(3, "live-import", &words_file);
    let _ = std::fs::remove_file(&words_file);
    let _ = connect;
}

/// Print the wallet files' `settings` table into the run log (mark line) —
/// diagnostics for the scan resume point (`scanned_height`) at each phase
/// transition. Read-only; run only while no Core in this process holds the
/// file (between stops / right after a start, before its scan).
fn probe_settings(dir: &Path, label: &str) {
    let out = Command::new("python3")
        .arg("-c")
        .arg(
            r#"
import glob, os, sqlite3, sys
for db in sorted(glob.glob(os.path.join(sys.argv[1], 'regtest', 'wallets', '*.sqlite'))):
    try:
        con = sqlite3.connect(db)
        print({k: v for k, v in con.execute('SELECT key, value FROM settings')})
    except Exception as e:
        print('settings read failed:', e)
"#,
        )
        .arg(dir)
        .output();
    if let Ok(o) = out {
        mark(&format!(
            "{label} settings: {}",
            String::from_utf8_lossy(&o.stdout).trim()
        ));
    }
}

/// Dump a failed phase's wallet files (settings/utxos/transactions rows;
/// `keys` as a count only — its content is secret, rule 8). Tells whether the
/// coin row was ever written in the file, independently of whatever snapshot
/// the run printed.
fn dump_wallet_dbs(dir: &Path) -> String {
    let out = Command::new("python3")
        .arg("-c")
        .arg(
            r#"
import glob, os, sqlite3, sys
dbs = glob.glob(os.path.join(sys.argv[1], 'regtest', 'wallets', '*.sqlite'))
if not dbs:
    print('no wallet dbs under', sys.argv[1])
for db in sorted(dbs):
    print('=== wallet db:', db)
    try:
        con = sqlite3.connect(db)
        for t in ('settings', 'utxos', 'transactions', 'addresses'):
            try:
                rows = con.execute('SELECT * FROM ' + t + ' LIMIT 12').fetchall()
                cols = [c[1] for c in con.execute('PRAGMA table_info(' + t + ')')]
                total = con.execute('SELECT COUNT(*) FROM ' + t).fetchone()[0]
                print(' ', t, ':', total, 'rows, cols:', cols)
                for r in rows:
                    print('   ', r)
            except sqlite3.OperationalError as e:
                print(' ', t, '(missing)', e)
        try:
            n = con.execute('SELECT COUNT(*) FROM keys').fetchone()[0]
            print('  keys:', n, 'rows (content omitted - secrets)')
        except sqlite3.OperationalError as e:
            print('  keys (missing)', e)
    except Exception as e:
        print(' open failed:', e)
"#,
        )
        .arg(dir)
        .output();
    match out {
        Ok(o) => format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        ),
        Err(e) => format!("wallet-db dump failed: {e}"),
    }
}

/// Run one phase in-process. P5-A0-F2's appear-rescan lets a single process
/// host the phase's sequential Cores (each start after the previous stopped),
/// so the per-phase child wrapper is retired (P6-W11). The phase gets a FRESH
/// data dir (phases 2/3 need their own). Panics with a wallet-db dump on
/// failure.
fn run_phase(phase: u8, tag: &str, words_file: &Path) {
    let dir = temp_dir(tag);
    let ok = match phase {
        1 => phase1(&dir, Some(words_file)),
        2 => phase2(&dir, Some(words_file)),
        3 => phase3(&dir),
        _ => panic!("unknown phase {phase}"),
    };
    if !ok {
        let dbdump = dump_wallet_dbs(&dir);
        panic!("phase {phase} ({tag}) failed\n--- wallet dbs ---\n{dbdump}");
    }
}

/// Phase 1: create through the UI; after the in-process restart on
/// the same data dir, fund the wallet and watch the coin land on Home;
/// write the words to the shared file for phase 2.
fn phase1(dir: &Path, words_file: Option<&Path>) -> bool {
    let connect = read_p2p_ports().unwrap_or_else(|e| panic!("harness ports: {e}"));
    let handle = start_core(dir.to_path_buf(), connect.clone());
    wait_steady_before_ui(&handle, "phase1 core#1");
    let words = phase_create(&handle);
    mark("phase1: UI create done; stopping core#1");
    handle.stop();
    mark("phase1: core#1 stopped; starting core#2");
    let handle = start_core(dir.to_path_buf(), connect.clone());
    wait_steady_before_ui(&handle, "phase1 core#2");
    fund_and_watch(&handle, FUND_CREATE_RTM);
    handle.stop();
    if let Some(f) = words_file {
        let words_s: Vec<&str> = words.iter().map(String::as_str).collect();
        if let Some(parent) = f.parent() {
            std::fs::create_dir_all(parent).unwrap_or_else(|e| panic!("words dir: {e}"));
        }
        std::fs::write(f, words_s.join(" ")).unwrap_or_else(|e| panic!("write words file: {e}"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o600));
        }
    }
    true
}

/// Phase 2: restore the SAME words in a fresh data dir; after the
/// in-process restart, the SAME balance must show on Home (same keys).
fn phase2(dir: &Path, words_file: Option<&Path>) -> bool {
    let words = match words_file {
        Some(f) => std::fs::read_to_string(f)
            .unwrap_or_else(|e| panic!("read words file: {e}"))
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>(),
        None => panic!("phase 2 needs the phase-1 words file"),
    };
    let connect = read_p2p_ports().unwrap_or_else(|e| panic!("harness ports: {e}"));
    let handle = start_core(dir.to_path_buf(), connect.clone());
    wait_steady_before_ui(&handle, "phase2 core#1");
    mark("phase2: restoring via UI on core#1");
    phase_restore(&handle, words);
    probe_settings(dir, "phase2 post-restore (core#1 up)");
    mark("phase2: UI restore done; stopping core#1");
    handle.stop();
    probe_settings(dir, "phase2 pre-core2");
    mark("phase2: core#1 stopped; starting core#2");
    let handle = start_core(dir.to_path_buf(), connect.clone());
    probe_settings(dir, "phase2 post-core2-start");
    // The restart-core startup scan resumes from the persisted
    // `scanned_height`: a short catch-up sync. Wait for the real condition
    // (steady state) instead of a fixed-duration poll — P5-A3-F1 decision 6.
    wait_steady_before_ui(&handle, "phase2 core#2");
    probe_settings(dir, "phase2 post-steady");
    watch_balance(&handle, FUND_CREATE_RTM);
    handle.stop();
    true
}

/// Phase 3: import a WIF; after the in-process restart, fund its
/// address and see its coin on Home.
fn phase3(dir: &Path) -> bool {
    let connect = read_p2p_ports().unwrap_or_else(|e| panic!("harness ports: {e}"));
    let handle = start_core(dir.to_path_buf(), connect.clone());
    wait_steady_before_ui(&handle, "phase3 core#1");
    phase_import(&handle, dir);
    handle.stop();
    let handle = start_core(dir.to_path_buf(), connect.clone());
    // The restarted Core opens the imported wallet LOCKED: its key lives
    // only in the encrypted vault, so `receive_address` has no address
    // source until the vault unlocks (HD/xpub wallets derive while locked;
    // imported keys materialize on unlock — the lock-screen flow).
    unlock(&handle);
    fund_and_watch(&handle, FUND_WIF_RTM);
    handle.stop();
    true
}
