//! One bootstrap for the binary and the tests (Fable 030 + P5-FX-001): boot
//! the REAL wiring `main.rs` used to build by hand on a fresh regtest temp
//! dir with a dead `connect` entry (NO node), and check what no test could
//! reach before — the app lands on today's first route, the handle answers
//! `snapshot`, [`RunningApp::tick`] drains the pump's initial snapshot into
//! the VM, and stopping the [`RunningApp`] stops the Core within the PLAN
//! §4.5 bound (5 s).
//!
//! P5-FX-001 (Fable 001) extends the same lifecycle: a wallet created on the
//! data dir through the real door means the NEXT bootstrap opens on the lock
//! screen (its only stack entry) — a wrong password stays on the lock screen
//! with the field cleared, a right one lands on Home, and Escape on Home
//! stays on Home (Home is the new root, nothing pops back to the lock).
//!
//! P5-FX-003 (Fable 003) adds the restart steps: a restart THROUGH THE
//! RUNNING APP'S HANDLE re-runs the handle's pump wiring against the NEW
//! Core — one `tick()` drains the hook's snapshot flush into the VM (the VM
//! has the new Core's snapshot) — and the network screen's "Reconnecting…"
//! (set by a network save) also clears on that snapshot flush.
//!
//! One process handles one `Core` (the runtime slot is global), so the whole
//! bootstrap lifecycle runs in a single test (the same shape as
//! `tests/core_handle.rs`).

#![allow(clippy::unwrap_used, clippy::expect_used)]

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
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use i_slint_backend_testing::{ElementHandle, init_no_event_loop};
use rl_core::api::{CreateWallet, SecretString, ServicesSettings, Settings, SyncPhase};
use rl_core::{Chain, Params};
use rl_gui::bootstrap::{RunningApp, bootstrap};
use rl_gui::config::GuiConfig;
use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::platform::{Key, PointerEventButton, WindowEvent};

// P6-X54: the shared real-input helpers (`support::input::clear_toasts_over`
// + `click`): a toast chip over a control takes its click, and headless a
// toast never times out, so a click while a Core runs clicks any chip over
// the control away first. The rest of the module stays unused in this
// binary, hence the module-scoped allow.
#[allow(dead_code)]
mod support;
use support::input::{clear_toasts_over, click};

/// The vault password for this test's wallet (a test constant, never printed).
const WORD: &str = "Bs8!kLq2#vXn";

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let p = std::env::temp_dir().join(format!(
        "rl-gui-bootstrap-{tag}-{}-{nanos}",
        std::process::id()
    ));
    if let Err(e) = std::fs::create_dir_all(&p) {
        panic!("test temp dir: {e}");
    }
    p
}

/// A port nothing listens on: bind to 0 (the OS picks a free port), take the
/// number, drop the listener. The driver's startup threads dial it and keep
/// failing — the dead-`connect` pattern of `tests/core_handle.rs`
/// (`handle_lifecycle_no_node`), chosen dynamically so it can never collide
/// with a live regtest harness port.
fn dead_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a throwaway port");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);
    port
}

/// One Escape keypress through the window (pattern: the testing backend has
/// no real keyboard — `window().dispatch_event(KeyPressed)`).
fn escape(app: &rl_gui::App) {
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
}

/// Drive the 200 ms tick by hand until `pred` holds (or the deadline): each
/// tick drains the pump's flushes into the VM and one Core result (including
/// the unlock outcome), exactly the body of the repeating timer.
fn pump_until(running: &RunningApp, pred: impl Fn(&rl_gui::vm::AppVm) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        running.tick();
        let done = {
            let v = running.app_vm.lock().expect("vm lock");
            pred(&v)
        };
        if done {
            return;
        }
        if Instant::now() >= deadline {
            panic!("pump_until: the expected state was not reached within 30 s");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The full bootstrap lifecycle, node-less (Fable 030 + P5-FX-001): fresh
/// dir → onboarding; create on the dir through the real door and stop → the
/// next bootstrap opens on the lock screen; wrong password stays locked with
/// the field cleared; a right one lands on Home, and Escape on Home stays.
#[test]
fn bootstrap_lifecycle_and_lock_first_route() {
    let _lock = CORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    // The testing backend is PER-THREAD (slint's context slot is thread-local;
    // see ui_cookbook's header): every test inits its own. Never share the
    // init across tests — a starved thread falls back to a real-time backend,
    // and `mock_single_click`'s 50 ms mock bump then races the real clock
    // into i-slint-core's monotonic-clock assert.
    init_no_event_loop();

    // A fresh regtest data dir + gui config with a dead connect entry.
    let dir = temp_dir("bootstrap");
    let mut cfg = GuiConfig::defaults(dir.clone());
    cfg.network = Chain::Regtest;
    cfg.connect = vec![("127.0.0.1".to_string(), dead_port())];

    // ── 1. Today's first route on a FRESH dir: no wallet, so the app starts
    //    on the welcome screen (P5-FX-002a item 1 — before it went straight
    //    to Create; P5-FX-001: the route is the wallet's state read from
    //    the runtime slot).
    let running = bootstrap(&cfg).expect("bootstrap runs the real wiring");
    {
        let vm = running.app_vm.lock().expect("vm lock");
        assert_eq!(vm.route(), Screen::OnboardingWelcome);
    }

    // ── 2. The handle answers `snapshot` through the door (the ledger-read
    //    path). The driver's startup threads are running, so a fresh dir has
    //    already moved toward `Headers` by the time the snapshot is read —
    //    the phase is one of the two pre-scan states, and with a dead peer
    //    nothing was ever persisted (height stays 0).
    {
        let (tx, rx) = mpsc::channel();
        running.handle.snapshot(move |res| {
            let _ = tx.send(res);
        });
        let Ok(Ok(snap)) = rx.recv_timeout(Duration::from_secs(30)) else {
            panic!("snapshot result did not arrive");
        };
        assert!(
            matches!(snap.sync.phase, SyncPhase::Idle | SyncPhase::Headers),
            "phase {:?} with a fresh dir and a dead peer",
            snap.sync.phase
        );
        assert_eq!(snap.sync.height, 0);
    }

    // ── 3. `tick()` runs the same body as the 200 ms timer: it drains the
    //    pump's flushes into the VM and the `latest` slot. The initial
    //    snapshot posts through the pump channel, so a bounded tick loop has
    //    to deliver it (under this backend the repeating timer never fires —
    //    the test drives the clock itself).
    let deadline = Instant::now() + Duration::from_secs(30);
    while running.latest.lock().expect("latest lock").is_none() && Instant::now() < deadline {
        running.tick();
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        running.latest.lock().expect("latest lock").is_some(),
        "the initial snapshot never reached the latest slot"
    );
    // The VM saw it too (without a wallet the route stays on the welcome
    // screen).
    {
        let vm = running.app_vm.lock().expect("vm lock");
        assert_eq!(vm.route(), Screen::OnboardingWelcome);
    }

    // ── 4. Create a wallet on the data dir THROUGH THE REAL DOOR (the Core
    //    API the GUI uses): the next launch must see it.
    {
        let (tx, rx) = mpsc::channel();
        running.handle.call(
            |core, rt| {
                rt.block_on(core.create_wallet(CreateWallet {
                    name: "bootstrap".to_owned(),
                    password: SecretString::new(WORD.to_owned()),
                    passphrase: None,
                }))
            },
            move |res| {
                let _ = tx.send(res);
            },
        );
        let res = rx
            .recv_timeout(Duration::from_secs(60))
            .expect("create result arrives");
        assert!(res.is_ok(), "create_wallet through the door: {res:?}");
    }

    // Stop the first app within the PLAN §4.5 bound.
    {
        let probe = running.handle.clone();
        let started = Instant::now();
        running.stop();
        assert!(
            probe.stop_flag().is_none(),
            "the driver is still running after stop"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "stopping the app took {:?} (bound: 5 s)",
            started.elapsed()
        );
    }

    // ── 5. The NEXT bootstrap on the SAME dir: a wallet exists → the lock
    //    screen is the only stack entry (Fable 001 — before, this launch
    //    showed "Create a wallet" and Create answered "a wallet already
    //    exists").
    let running = bootstrap(&cfg).expect("second bootstrap runs the real wiring");
    {
        let vm = running.app_vm.lock().expect("vm lock");
        assert_eq!(
            vm.route(),
            Screen::Lock,
            "a wallet opens on the lock screen"
        );
        assert!(!vm.is_unlocked(), "the restarted Core starts locked");
    }

    // The lock field and the Unlock button, by their accessible labels.
    let pw = ElementHandle::find_by_accessible_label(running.app.as_ref(), "Password")
        .next()
        .expect("the password field");
    let unlock = ElementHandle::find_by_accessible_label(running.app.as_ref(), "Unlock")
        .next()
        .expect("the Unlock button");

    // ── 6. WRONG password: type it, press the unlock element → still on the
    //    lock screen, the error line shows and the field is cleared (focus
    //    stays in the field; under the testing backend the nested focus call
    //    drops window focus — the field's value is what we assert here).
    pw.set_accessible_value("definitely-wrong");
    clear_toasts_over(&running.app, &unlock, "Unlock");
    click(running.app.as_ref(), &unlock);
    pump_until(&running, |v| {
        !v.unlock_in_flight() && v.route() == Screen::Lock
    });
    assert_eq!(
        running.app.global::<rl_gui::Lock>().get_error().as_str(),
        "Wrong password"
    );
    assert_eq!(
        running.app.global::<rl_gui::Lock>().get_password().as_str(),
        "",
        "a wrong password clears the field"
    );
    {
        let vm = running.app_vm.lock().expect("vm lock");
        assert_eq!(vm.route(), Screen::Lock);
        assert!(!vm.is_unlocked());
    }

    // ── 7. RIGHT password: the unlock element again → Home.
    pw.set_accessible_value(WORD);
    clear_toasts_over(&running.app, &unlock, "Unlock");
    click(running.app.as_ref(), &unlock);
    pump_until(&running, |v| v.route() == Screen::Home);
    {
        let vm = running.app_vm.lock().expect("vm lock");
        assert_eq!(vm.route(), Screen::Home);
        assert!(vm.is_unlocked());
    }

    // ── 8. Escape on Home STAYS on Home: the unlock made Home the NEW ROOT
    //    (P5-FX-001), so there is no lock screen to pop back to. (A toast on
    //    screen would take the first Escape — dismiss it first, then check
    //    the route.)
    if running.app.get_toast_visible() {
        escape(&running.app);
    }
    escape(&running.app);
    {
        let vm = running.app_vm.lock().expect("vm lock");
        assert_eq!(
            vm.route(),
            Screen::Home,
            "Escape on the new root stays on Home"
        );
    }

    // ── 8b. Fable 003 (P5-FX-003): restart THROUGH THE RUNNING APP'S HANDLE
    //    (the Fast-restore / network-save shape). The handle re-runs its pump
    //    wiring against the NEW Core — one `tick()` drains the hook's
    //    snapshot flush into the VM (the bus does not replay; with a dead
    //    peer nothing emits events, so only that flush can refill the slot).
    {
        let (tx, rx) = mpsc::channel();
        running.handle.restart(cfg.to_core_config(), move |res| {
            let _ = tx.send(res);
        });
        let res = rx
            .recv_timeout(Duration::from_secs(60))
            .expect("restart result arrives");
        assert!(res.is_ok(), "restart through the handle: {res:?}");
        // The restarted Core is a fresh generation: it starts locked
        // (Fable 001), unlike the unlocked one that just went down.
        let (tx, rx) = mpsc::channel();
        running.handle.call(
            |core, _rt| core.wallet_status(),
            move |res| {
                let _ = tx.send(res);
            },
        );
        let Ok(Ok(status)) = rx.recv_timeout(Duration::from_secs(30)) else {
            panic!("wallet status did not arrive");
        };
        assert!(
            status.exists && !status.unlocked,
            "the restarted Core is fresh and locked"
        );
        // Reset the handoff slot: whatever refills it next can only be the
        // NEW Core's snapshot flush (the old pump exited with its bus).
        *running.latest.lock().expect("latest lock") = None;
        let latest = Arc::clone(&running.latest);
        pump_until(&running, |_| latest.lock().expect("latest lock").is_some());
        let flush = running
            .latest
            .lock()
            .expect("latest lock")
            .clone()
            .expect("the snapshot flush refilled the slot");
        assert!(
            flush.sync.is_some() && flush.peers.is_some() && flush.balances.is_some(),
            "the flush carries the new Core's full state"
        );
        {
            let vm = running.app_vm.lock().expect("vm lock");
            assert!(
                vm.home().sync().is_some(),
                "the VM has the new Core's snapshot"
            );
        }
    }

    // ── 8c. Fable 003 (item 2): the network screen's "Reconnecting…" — set
    //    by a network save — ALSO clears on that snapshot flush: the flush
    //    carries `sync`, so the Fable 043 predicate fires without a `Sync`
    //    event following (node-less: none ever will).
    {
        {
            let mut v = running.app_vm.lock().expect("vm lock");
            v.on_save_network();
        }
        {
            let v = running.app_vm.lock().expect("vm lock");
            assert!(
                v.settings().restarting(),
                "Reconnecting… is up while the restart runs"
            );
        }
        pump_until(&running, |v| !v.settings().restarting());
        {
            let v = running.app_vm.lock().expect("vm lock");
            assert!(
                !v.settings().restarting(),
                "the snapshot flush cleared Reconnecting…"
            );
        }
    }

    // ── 9. Stopping the (unlocked) app stops the Core within the bound.
    let probe = running.handle.clone();
    let started = Instant::now();
    running.stop();
    assert!(
        probe.stop_flag().is_none(),
        "the driver is still running after stop"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "stopping the app took {:?} (bound: 5 s)",
        started.elapsed()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// P5-FX-012: Home's rows + fiat line, and the Send form's balance, against a
// LIVE regtest harness. Decision 2: no harness → `E2E-SKIP:` marker and pass
// (G0 allows; G1 requires the marker absent) — the harness is taken down at
// test end, including on a mid-test panic (`HarnessDown`). The node-less
// `bootstrap_lifecycle_and_lock_first_route` above shares this process's
// global Core runtime slot, so the two tests serialize on `CORE_LOCK`.

/// The amount the harness faucet pays the test wallet (RTM).
const LIVE_FUND_RTM: f64 = 105.0;

/// Serializes the two tests in this binary (one process handles one `Core`).
static CORE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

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
/// and return the node P2P ports. `None` → the harness could not come up;
/// the caller prints `E2E-SKIP:` and passes (decision 2).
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

/// Parse the `"p2p_port": <n>` values (in order) out of the env json without
/// a JSON dependency (rl-gui's deps are closed).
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
        let len = digits
            .chars()
            .take_while(|c: &char| c.is_ascii_digit())
            .count();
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
/// mid-test panic (decision 2: `regtest down` at the end).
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

fn mark(msg: &str) {
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    eprintln!("[{t:.1}] {msg}");
}

/// Fund `addr` from the harness faucet, mine the payment (`mine-tx`: waits
/// for the IS lock) and settle the ChainLock up to the tip (the coin is
/// final on Home).
fn fund_and_settle(addr: &str, rtm: f64) {
    let amt = format!("{rtm}");
    let out = xtask_regtest("fund", &[addr, &amt]);
    if !out.status.success() {
        panic!(
            "regtest fund {addr} {amt} failed:\n{}",
            tail(&out.stderr, 10)
        );
    }
    let txid = fund_txid(&out.stdout);
    mine_tx(&txid);
    settle();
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

/// `regtest mine-tx <txid>`: waits for the IS lock, mines the block, retries
/// through the fallback paths, dies if the tx stays unmined.
fn mine_tx(txid: &str) {
    let out = xtask_regtest("mine-tx", &[txid]);
    if !out.status.success() {
        panic!(
            "regtest mine-tx {txid} failed:\n{}\n{}",
            tail(&out.stdout, 10),
            tail(&out.stderr, 10)
        );
    }
    mark(&format!("mined {txid}"));
}

/// `regtest settle`: the ChainLock up to the tip (finality for the
/// just-mined blocks).
fn settle() {
    let out = xtask_regtest("settle", &[]);
    if !out.status.success() {
        panic!("regtest settle failed:\n{}", tail(&out.stderr, 10));
    }
    mark("settled (ChainLock up to the tip)");
}

/// Drive the 200 ms tick by hand until `pred` holds or `timeout` elapses
/// (the `pump_until` variant with an explicit deadline — the live waits run
/// longer than its fixed 30 s).
fn pump_until_deadline(
    running: &RunningApp,
    label: &str,
    timeout: Duration,
    pred: impl Fn(&rl_gui::vm::AppVm) -> bool,
) {
    let deadline = Instant::now() + timeout;
    loop {
        running.tick();
        let done = {
            let v = running.app_vm.lock().expect("vm lock");
            pred(&v)
        };
        if done {
            return;
        }
        if Instant::now() >= deadline {
            panic!("pump_until_deadline: {label} (within {timeout:?})");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// One `Core::fiat_price` through the door (the exact call shape the VM's
/// fetch uses): the price, or `None`.
fn door_fiat_price(handle: &rl_gui::core_handle::CoreHandle) -> Option<rl_core::api::FiatPrice> {
    let (tx, rx) = mpsc::channel();
    handle.call(
        |core, rt| rt.block_on(core.fiat_price()),
        move |res| {
            let _ = tx.send(res);
        },
    );
    match rx.recv_timeout(Duration::from_secs(30)) {
        Ok(Ok(price)) => price,
        other => panic!("fiat_price result did not arrive: {other:?}"),
    }
}

/// Stop a running app and assert the driver actually stopped. The 5 s close
/// bound (PLAN §4.5) is enforced BY the bootstrap (watchdog warn + detach),
/// so no wall-clock assert here — a live Core's stop can just cross it;
/// what the test owns is that the driver is gone, not how close to the
/// bound it was.
fn stop_app(running: RunningApp) {
    let probe = running.handle.clone();
    let started = Instant::now();
    running.stop();
    let deadline = Instant::now() + Duration::from_secs(30);
    while probe.stop_flag().is_some() {
        if Instant::now() >= deadline {
            panic!("the driver is still running 30 s after stop");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    mark(&format!(
        "app stopped cleanly in {:?} (the 5 s close bound is the bootstrap's to enforce)",
        started.elapsed()
    ));
}

/// P5-FX-012 (Fable 012, 009 c/d), live: a regtest temp dir with a wallet
/// and booked history rows → Home shows the rows after unlock (seeded by one
/// `Core::history` call), the Send form's Available follows a balance event
/// (Core's confirmed spendable), and with the services price toggle OFF the
/// fiat lines stay hidden (no fetch — PLAN §6.10).
#[test]
fn bootstrap_live_home_rows_and_price_off() {
    let _lock = CORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    // The testing backend is PER-THREAD (slint's context slot is thread-local;
    // see ui_cookbook's header): every test inits its own. Never share the
    // init across tests — a starved thread falls back to a real-time backend,
    // and `mock_single_click`'s 50 ms mock bump then races the real clock
    // into i-slint-core's monotonic-clock assert.
    init_no_event_loop();

    // Harness up (decision 2): no harness → `E2E-SKIP:` marker + pass; it is
    // taken down at test end (including on a panic).
    let Some(ports) = bring_up() else {
        early_return!("E2E-SKIP: no regtest harness (run `cargo xtask regtest up`)");
        return;
    };
    let _down = HarnessDown;

    let dir = temp_dir("live-home");
    let mut cfg = GuiConfig::defaults(dir.clone());
    cfg.network = Chain::Regtest;
    cfg.connect = ports;

    // ── App #1: a FRESH data dir with a live peer. Onboarding route — the
    //    wallet-less app opens on WELCOME (P5-FX-002a item 1; the flow is
    //    driven through the Core API below, not the GUI choices) — the
    //    no-wallet Core syncs the short regtest chain, warming the env
    //    before the wallet's scan runs (a cold env stalls scans, P5-A2-E).
    let running = bootstrap(&cfg).expect("bootstrap runs the real wiring");
    {
        let vm = running.app_vm.lock().expect("vm lock");
        assert_eq!(vm.route(), Screen::OnboardingWelcome);
    }
    pump_until_deadline(
        &running,
        "the no-wallet sync catches up (env warm)",
        Duration::from_secs(90),
        |v| {
            v.home().sync().is_some_and(|s| {
                s.phase == SyncPhase::SteadyState || (s.phase == SyncPhase::Headers && s.height > 0)
            })
        },
    );

    // Create a wallet on the data dir THROUGH THE REAL DOOR (the Core API
    // the GUI uses), then turn the price toggle OFF — before any price
    // fetch, so nothing ever dials the price endpoint.
    {
        let (tx, rx) = mpsc::channel();
        running.handle.call(
            |core, rt| {
                rt.block_on(core.create_wallet(CreateWallet {
                    name: "bootstrap".to_owned(),
                    password: SecretString::new(WORD.to_owned()),
                    passphrase: None,
                }))
            },
            move |res| {
                let _ = tx.send(res);
            },
        );
        let res = rx
            .recv_timeout(Duration::from_secs(60))
            .expect("create result arrives");
        assert!(res.is_ok(), "create_wallet through the door: {res:?}");
    }
    {
        let (tx, rx) = mpsc::channel();
        running.handle.call(
            |core, rt| {
                rt.block_on(core.set_settings(Settings {
                    fee_rate_sats_per_vb: None,
                    paranoid: false,
                    services: ServicesSettings {
                        fiat_price: false,
                        ..Default::default()
                    },
                }))
            },
            move |res| {
                let _ = tx.send(res);
            },
        );
        let res = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("set_settings result arrives");
        assert!(res.is_ok(), "set_settings through the door: {res:?}");
    }

    // A receive address, then fund + mine + settle: one FINAL coin, +105 RTM.
    let addr_s = {
        let (tx, rx) = mpsc::channel();
        running.handle.receive_address(None, move |res| {
            let _ = tx.send(res);
        });
        let Ok(Ok(addr)) = rx.recv_timeout(Duration::from_secs(30)) else {
            panic!("receive_address did not arrive");
        };
        addr.display(&Params::REGTEST)
    };
    fund_and_settle(&addr_s, LIVE_FUND_RTM);

    // The wallet books the coin: a `TxChanged` upserts the Home row and a
    // `BalanceChanged` flush feeds the Send form's spendable (item 3 — the
    // production path; no test-side `set_spendable`).
    pump_until_deadline(
        &running,
        "the funded row is booked",
        Duration::from_secs(240),
        |v| {
            v.home()
                .rows(rl_gui::vm::home::unix_now())
                .iter()
                .any(|r| r.trailing == format!("+{LIVE_FUND_RTM:.2} RTM"))
        },
    );

    // Item 3: the balance event reaches the VM (Core's confirmed spendable —
    // the number Home shows). P6-V41b (finding 069 item 1): app #1 sits on
    // Welcome, so the hidden Home and Send globals are written when their
    // screens are entered — app #2 below checks both on screen, through
    // the real controls.
    {
        let vm = running.app_vm.lock().expect("vm lock");
        assert_eq!(
            vm.home().balances().confirmed_sats,
            (LIVE_FUND_RTM as u64) * 100_000_000,
            "the balance event reached the Home VM"
        );
    }

    // Stop app #1 (the bootstrap enforces the close bound; the test asserts
    // the driver is gone).
    stop_app(running);

    // ── App #2 on the SAME dir: a wallet exists → the lock screen is the
    //    only stack entry (Fable 001).
    let running = bootstrap(&cfg).expect("second bootstrap runs the real wiring");
    {
        let vm = running.app_vm.lock().expect("vm lock");
        assert_eq!(vm.route(), Screen::Lock);
        assert!(!vm.is_unlocked());
    }

    // Unlock through the UI (the lock field + Unlock button, by their
    // accessible labels — the node-less test's pattern).
    let pw = ElementHandle::find_by_accessible_label(running.app.as_ref(), "Password")
        .next()
        .expect("the password field");
    let unlock = ElementHandle::find_by_accessible_label(running.app.as_ref(), "Unlock")
        .next()
        .expect("the Unlock button");
    pw.set_accessible_value(WORD);
    clear_toasts_over(&running.app, &unlock, "Unlock");
    click(running.app.as_ref(), &unlock);
    pump_until_deadline(
        &running,
        "unlock lands on Home",
        Duration::from_secs(60),
        |v| v.route() == Screen::Home,
    );

    // Item 1: a fresh Core does not replay old `TxChanged`s — Home's rows
    // arrive from the ONE seed `Core::history` call the unlock fired
    // (`enter_home`): they must show up, not stay "No activity yet".
    pump_until_deadline(
        &running,
        "the seed history fills Home's rows",
        Duration::from_secs(60),
        |v| !v.home().rows(rl_gui::vm::home::unix_now()).is_empty(),
    );
    {
        let vm = running.app_vm.lock().expect("vm lock");
        let rows = vm.home().rows(rl_gui::vm::home::unix_now());
        assert_eq!(rows.len(), 1, "exactly one ledger row");
        assert_eq!(rows[0].trailing, "+105.00 RTM", "the funded coin's row");
        // Fable 031 (B4): an unlabelled row is titled by direction — the
        // funded coin is a net gain, so "Received" (before: "Raptoreum").
        assert_eq!(rows[0].title, "Received", "an unlabelled received row");
    }

    // Home is shown: its Available is the funded balance.
    assert_eq!(
        running
            .app
            .global::<rl_gui::Home>()
            .get_available_text()
            .as_str(),
        "105.00 RTM"
    );

    // The snapshot flush (item 3) fed the Send form's Available too: same
    // number as Home's Available, across the restart. P6-V41b: the form is
    // shown through Home's real Send button — the pass that shows it writes
    // the latest amount.
    let send = ElementHandle::find_by_accessible_label(running.app.as_ref(), "Send")
        .find(|e| e.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::Button))
        .expect("Home's Send button");
    clear_toasts_over(&running.app, &send, "Home's Send button");
    click(running.app.as_ref(), &send);
    pump_until_deadline(
        &running,
        "Home's Send button shows the form",
        Duration::from_secs(10),
        |v| v.route() == Screen::Send,
    );
    assert_eq!(
        running
            .app
            .global::<rl_gui::SendForm>()
            .get_spendable_text()
            .as_str(),
        "105",
        "Available survives the restart via the snapshot flush"
    );

    // Price toggle OFF → no fetch → the fiat lines hide (PLAN §6.10): Home's
    // line, the Send form's RTM/fiat availability, the VM's state — and Core
    // itself answers `None` through the door (the VM's exact call shape).
    assert!(
        !running.app.global::<rl_gui::Home>().get_fiat_visible(),
        "no fiat line on Home with the toggle off"
    );
    assert!(
        !running
            .app
            .global::<rl_gui::SendForm>()
            .get_fiat_available(),
        "the RTM/fiat toggle stays disabled with the toggle off"
    );
    {
        let vm = running.app_vm.lock().expect("vm lock");
        assert!(vm.home().fiat().is_none());
    }
    assert!(
        door_fiat_price(&running.handle).is_none(),
        "toggle off → Core returns None (no request made)"
    );

    // Stop the second app (same as above).
    stop_app(running);
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-V04 (finding 012): the GUI's start on a data folder another copy holds.
/// `bootstrap` returns `StartFailure::AlreadyRunning` (not a generic start
/// error), and the start-failure window main shows for it carries the plain
/// message, no "Reset network settings" and a working "Quit". Once the other
/// copy lets go, the same bootstrap starts.
#[test]
fn bootstrap_on_a_locked_folder_shows_the_already_running_window() {
    use i_slint_backend_testing::AccessibleRole;
    use rl_core::data_dir::DataDirLock;
    use rl_gui::bootstrap::{StartFailure, StartFailureAction, start_failure_window};

    let _lock = CORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    init_no_event_loop();
    let dir = temp_dir("v04-locked");
    let mut cfg = GuiConfig::defaults(dir.clone());
    cfg.network = Chain::Regtest;
    cfg.connect = vec![("127.0.0.1".to_string(), dead_port())];

    // The first copy's lock (held by this test, as another process would).
    let held = DataDirLock::acquire(&dir, Chain::Regtest).expect("hold the lock");
    let failure = match bootstrap(&cfg) {
        Ok(running) => {
            running.stop();
            panic!("a second copy started on a locked data folder");
        }
        Err(e) => e,
    };
    assert_eq!(failure, StartFailure::AlreadyRunning);

    let (win, choice) = start_failure_window(&failure, &cfg).expect("the window builds");
    win.show().expect("the window shows");
    assert_eq!(
        win.get_message().as_str(),
        "Raptor Lite is already running with this wallet folder."
    );
    assert!(
        ElementHandle::find_by_accessible_label(&win, "Reset network settings")
            .next()
            .is_none(),
        "no Reset button for an already-running start"
    );
    let quit = ElementHandle::find_by_accessible_label(&win, "Quit")
        .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
        .expect("a Quit button renders");
    quit.mock_single_click(PointerEventButton::Left);
    assert_eq!(
        *choice.lock().unwrap_or_else(|p| p.into_inner()),
        StartFailureAction::Quit
    );
    drop(win);

    // The other copy exits: the start goes through.
    drop(held);
    let running = bootstrap(&cfg).expect("starts once the lock is free");
    running.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X40 (review C2): the start-failure window wears the config's theme and colour scheme,
/// so a failed first start shows the same Light + Blue the app would, and a user's own
/// choice (here Dark + Ink) carries over.
#[test]
fn start_failure_window_wears_the_config_theme() {
    use rl_gui::bootstrap::{StartFailure, start_failure_window};
    use rl_gui::config::{Scheme, Theme};

    init_no_event_loop();
    let dir = temp_dir("x40-start-error-theme");
    let failure = StartFailure::Failed("test failure".to_string());

    let cfg = GuiConfig::defaults(dir.clone());
    let (win, _choice) = start_failure_window(&failure, &cfg).expect("the window builds");
    let theme = win.global::<rl_gui::Theme>();
    assert_eq!(
        theme.get_scheme(),
        Scheme::Blue.index(),
        "a new install: Blue"
    );
    assert!(!theme.get_dark(), "a new install: light");
    drop(win);

    let mut cfg = GuiConfig::defaults(dir.clone());
    cfg.theme = Theme::Dark;
    cfg.scheme = Scheme::Ink;
    let (win, _choice) = start_failure_window(&failure, &cfg).expect("the window builds");
    let theme = win.global::<rl_gui::Theme>();
    assert_eq!(theme.get_scheme(), Scheme::Ink.index(), "the saved scheme");
    assert!(theme.get_dark(), "the saved dark theme");
    drop(win);
    let _ = std::fs::remove_dir_all(&dir);
}
