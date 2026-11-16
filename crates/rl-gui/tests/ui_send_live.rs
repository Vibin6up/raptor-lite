//! Send LIVE e2e (P5-A3-E): a PLAIN send and a FUTURE send from the UI on
//! the regtest harness.
//!
//! One child process (the test binary re-executes itself with `RL_SEND_PHASE`
//! set), mirroring `ui_onboarding_live.rs`:
//!
//! 1. A fresh wallet created THROUGH the UI (the onboarding form), funded
//!    10 RTM by the harness (`fund` + `mine-tx` + `settle`).
//! 2. A PLAIN send of 1 RTM to the faucet's address through the form
//!    (address / amount / label → Next) and the review sheet (password →
//!    Confirm and send). The harness sees the tx in node0's mempool; on the
//!    Activity screen the row goes Pending → Confirmed 1 → Final (after
//!    `settle`).
//! 3. A FUTURE send of 1 RTM to the wallet's own address with `Unlock after
//!    (blocks)` = N: the sheet's "Make this a Future" expander rebuilds the
//!    draft, confirm broadcasts; Home then shows the locked balance and the
//!    Futures screen walks the countdown: `in N blocks` → `in N−1 blocks` →
//!    `in 1 block` (one block left — the card's wording) → `Spendable`
//!    (maturity: `future_mature` fires at depth N, i.e. N−1 blocks past the
//!    confirming block; the flag flips when the wallet re-fetches the locks
//!    — re-entering the screen does that). P6-FUT-1 classifies a future
//!    sent to our OWN address as `Incoming` (a lock coin paying our own
//!    address — the utxo path), so the lifecycle is walked in the Incoming
//!    section, not Outgoing (that one lists futures sent for other
//!    addresses only).
//!
//! The testing backend has NO event loop (`init_no_event_loop`): a probe run
//! under this backend returns `Err(NoEventLoopProvider)` from
//! `slint::invoke_from_event_loop`, so the door results (draft / confirm)
//! are teed by [`LiveDoor`] into channels and the test applies them with
//! the SAME public functions the wiring's event-loop hops would call
//! (`send::apply_plain_draft`, `send::apply_draft_result`,
//! `send::finish_confirm`). Every `Core` call underneath stays real:
//! drafts, confirms, the P2P broadcast, the sync.
//!
//! Decision 2 (card): no harness → the `E2E-SKIP:` marker and a pass (G0
//! allows it, G1 fails); the harness comes down at the end of the parent,
//! on panic included (`HarnessDown`).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use i_slint_backend_testing::{ElementHandle, init_no_event_loop};
use rl_core::api::{
    AssetSendRequest, CoreConfig, CoreError, Draft, DraftId, SecretString, SendAmount, SendRequest,
};
use rl_core::driver::LiveDriver;
use rl_core::{Address, Chain, Params, Txid};
use rl_gui::core_handle::CoreHandle;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm, send};
use slint::ComponentHandle;
use slint::Model;
use slint::platform::{Key, PointerEventButton, WindowEvent};

/// The vault password shared by the wallet this test creates (a test
/// constant, never printed — closed lane).
const PASSWORD: &str = "send-live-9";
/// Funding amount (RTM) for the created wallet.
const FUND_RTM: f64 = 10.0;
/// Each send's amount (sats; 1 RTM).
const SEND_SATS: u64 = 100_000_000;
/// The future send's maturity (the "Unlock after (blocks)" value, N).
const MATURITY_N: u32 = 3;
/// How long a live balance may take to converge (header sync + the
/// IS-locked funding tx).
const BALANCE_WAIT: Duration = Duration::from_secs(240);

// ---------------------------------------------------------------------------
// harness plumbing (the ui_onboarding_live.rs shape)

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
        eprintln!(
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
            eprintln!("E2E-SKIP: {msg}");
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
/// mid-test panic (card decision 2: `regtest down` at the end).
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
    let p = std::env::temp_dir().join(format!(
        "rl-gui-send-live-{tag}-{}-{nanos}",
        std::process::id()
    ));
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

fn mark(msg: &str) {
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    eprintln!("[{t:.1}] {msg}");
}

/// One phase's event pump: a channel receiving the pump's `UiFlush`es
/// (mirrors `main.rs`; a new pump is required after every `CoreHandle`
/// start because the old bus dies with the old `Core`). Each pump posts one
/// initial snapshot through the same channel on start (mirrors `main.rs`'s
/// post-spawn flush, P5-A2-E): state booked before the pump subscribed never
/// replays.
struct Pumped {
    rx: mpsc::Receiver<rl_gui::events::UiFlush>,
}

impl Pumped {
    /// Spawn the pump on the handle's current event bus.
    fn start(handle: &CoreHandle) -> Self {
        let (tx, rx) = mpsc::channel::<rl_gui::events::UiFlush>();
        let pump_handle = handle.clone();
        let lag_tx = tx.clone();
        let init_tx = tx.clone(); // the initial snapshot posts through it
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
        let init_handle = handle.clone();
        init_handle.snapshot(move |res| match res {
            Ok(snap) => {
                let _ = init_tx.send(rl_gui::events::snapshot_to_flush(snap));
            }
            Err(e) => eprintln!("event pump: initial snapshot failed: {e}"),
        });
        Self { rx }
    }

    /// Apply every pending flush to the app VM (what the app's 200 ms tick
    /// does) and feed the send form its spendable balance the production
    /// bootstrap would: `confirmed + unconfirmed` sats (the future-locked
    /// bucket is reserved, never spendable).
    fn drain(
        &self,
        app: &Rc<rl_gui::App>,
        vm: &Mutex<AppVm>,
        send_vm: Option<&Mutex<send::SendVm>>,
    ) {
        while let Ok(flush) = self.rx.try_recv() {
            {
                let mut v = vm.lock().expect("vm lock");
                v.handle_flush(&flush);
            }
            if let Some(sv) = send_vm
                && let Some(balances) = flush.balances
            {
                let mut g = sv.lock().expect("send vm lock");
                g.set_spendable(
                    balances
                        .confirmed_sats
                        .saturating_add(balances.unconfirmed_sats),
                );
                send::sync(app, &mut g);
            }
        }
    }

    /// One wait pass: advance one Slint evaluation pass (a
    /// `set_accessible_value` reaches the VM only on the next evaluation —
    /// the headless restore test's `flush`, P5-A2-1), drain the pump, pump
    /// the app VM's `Core` results.
    fn pass(
        &self,
        app: &Rc<rl_gui::App>,
        vm: &Mutex<AppVm>,
        send_vm: Option<&Mutex<send::SendVm>>,
    ) {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
        self.drain(app, vm, send_vm);
        let mut v = vm.lock().expect("vm lock");
        let _ = v.pump_results();
    }
}

fn key(app: &Rc<rl_gui::App>, k: Key) {
    app.window()
        .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
}

/// An element by its accessible label (the headless send tests' `find`).
fn find(app: &rl_gui::App, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app, label)
        .next()
        .unwrap_or_else(|| panic!("no element with accessible label {label:?}"))
}

/// The available balance in RTM shown on Home (`available-text`).
fn home_rtm(app: &rl_gui::App) -> f64 {
    let t = app.global::<rl_gui::Home>().get_available_text();
    let num = t.as_str().split_whitespace().next().unwrap_or("0");
    num.parse::<f64>().unwrap_or(0.0)
}

/// The locked (futures) balance in RTM shown on Home (`locked-text`).
fn locked_rtm(app: &rl_gui::App) -> f64 {
    let t = app.global::<rl_gui::Home>().get_locked_text();
    let num = t.as_str().split_whitespace().next().unwrap_or("0");
    num.parse::<f64>().unwrap_or(0.0)
}

/// A one-shot snapshot (blocks on the callback).
fn snapshot_once(handle: &CoreHandle) -> rl_core::api::Snapshot {
    let (tx, rx) = mpsc::channel::<Result<rl_core::api::Snapshot, CoreError>>();
    handle.snapshot(move |r| {
        let _ = tx.send(r);
    });
    match rx.recv() {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => panic!("snapshot: {e}"),
        Err(_) => panic!("snapshot channel closed"),
    }
}

/// The wallet's CONFIRMED balance (sats).
fn confirmed_sats(handle: &CoreHandle) -> u64 {
    snapshot_once(handle).balances.confirmed_sats
}

/// A one-line snapshot (sync phase + heights + peers + balances), for the
/// diagnostics.
fn snapshot_line(handle: &CoreHandle) -> String {
    let s = snapshot_once(handle);
    format!(
        "sync={:?} h{}/{} peers={} bal(c/u/l)={}/{}/{}",
        s.sync.phase,
        s.sync.height,
        s.sync.target_height,
        s.sync.peers,
        s.balances.confirmed_sats,
        s.balances.unconfirmed_sats,
        s.balances.future_locked_sats,
    )
}

/// Wait until the Core's SPV side is steady while the wallet is still empty,
/// BEFORE the UI onboarding runs (the dead-ledger scan gap — see
/// ui_onboarding_live.rs `wait_steady_before_ui`).
fn wait_steady_before_ui(handle: &CoreHandle, label: &str) {
    let end = Instant::now() + Duration::from_secs(60);
    while Instant::now() < end {
        if snapshot_line(handle).contains("sync=SteadyState") {
            mark(&format!("{label}: steady before UI (wallet still empty)"));
            return;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    panic!(
        "{label}: no steady state within 60s (snapshot: {})",
        snapshot_line(handle)
    );
}

/// Pump until Home shows at least `rtm` RTM available AND the Core reports
/// that many confirmed sats (the coin landed in a block and synced).
fn wait_home_confirmed(
    app: &Rc<rl_gui::App>,
    vm: &Mutex<AppVm>,
    pump: &Pumped,
    handle: &CoreHandle,
    rtm: f64,
    deadline: Duration,
) {
    let target = (rtm * 1e8).round() as u64;
    let end = Instant::now() + deadline;
    loop {
        pump.pass(app, vm, None);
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
                snapshot_line(handle),
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Build a fresh `App` + `AppVm` on `screen`, wired, started.
fn fresh_app(handle: &CoreHandle, screen: Screen) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    // P5-FX-002a: the default test window (480x693) is below the 720 px rail
    // threshold, so the narrow-window top bar now shows and pushes the ~650
    // px-tall send form below the fold ("Next" missing from the visibility
    // search) — an explicit 1024x900 keeps everything above the fold, as in
    // the headless send-form tests.
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        Some(handle.clone()),
        Duration::from_secs(3600),
        screen,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    (app, vm)
}

/// A fresh `Core` on `dir` (takes the process's runtime slot), with the
/// driver's startup + steady-state pump threads spawned exactly as
/// `main.rs` does.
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
    let (tx, rx) = mpsc::channel::<Result<Address, CoreError>>();
    handle.receive_address(None, move |r| {
        let _ = tx.send(r);
    });
    rx.recv()
        .unwrap_or_else(|e| panic!("receive_address channel closed: {e}"))
        .unwrap_or_else(|e| panic!("receive_address: {e}"))
}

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

/// Create a wallet through the UI (the ui_onboarding_live phase-create
/// shape): name/password → Create → words → "I wrote them down" → verify the
/// three named positions → the services screen (P5-FX-002a item 5: the
/// create flow ends there, like import). Returns the words (never printed).
fn ui_create_wallet(app: &Rc<rl_gui::App>, vm: &Rc<Mutex<AppVm>>, pump: &Pumped) -> Vec<String> {
    // Tab to the name field (the testing backend lands no initial focus).
    for _ in 0..16 {
        if app.get_onboarding_name_focused() {
            break;
        }
        key(app, Key::Tab);
    }
    assert!(
        app.get_onboarding_name_focused(),
        "Tab lands in the name field"
    );
    fill_id_fields(app, "live-send");
    find(app, "Create wallet").mock_single_click(PointerEventButton::Left);

    pump_until(app, vm, pump, None, Duration::from_secs(60), |v| {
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

    find(app, "I wrote them down").mock_single_click(PointerEventButton::Left);
    pump_until(app, vm, pump, None, Duration::from_secs(30), |v| {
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
    find(app, "Verify").mock_single_click(PointerEventButton::Left);
    // P5-FX-002a item 5: create ends on the outbound-services screen
    // (like the import flow) — the route is no longer straight to Home.
    pump_until(app, vm, pump, None, Duration::from_secs(60), |v| {
        v.route() == Screen::OnboardingServices
    });
    words
}

/// Drain the pump (and the app VM's results) until `pred` holds (or the
/// deadline). `send_vm` is `Some` once the send flow is wired, so every
/// balance flush also feeds the form's spendable line.
fn pump_until(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    send_vm: Option<&Mutex<send::SendVm>>,
    deadline: Duration,
    pred: impl Fn(&AppVm) -> bool,
) {
    let end = Instant::now() + deadline;
    loop {
        pump.pass(app, vm, send_vm);
        let v = vm.lock().expect("vm lock");
        let done = pred(&v);
        drop(v);
        if done {
            return;
        }
        if Instant::now() >= end {
            panic!("pump_until: the expected state was not reached within {deadline:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Push the route (the same `AppVm::navigate` the navigation buttons fire).
fn navigate(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    send_vm: Option<&Mutex<send::SendVm>>,
    screen: Screen,
) {
    {
        let mut v = vm.lock().expect("vm lock");
        v.navigate(screen);
    }
    mark(&format!("route → {screen:?}"));
    pump.pass(app, vm, send_vm);
}

/// Fund `addr` from the harness faucet, mine the payment (`mine-tx`: waits
/// for the IS lock), settle the ChainLock up to the tip (the coin is final
/// on Home). Returns the funded txid.
fn fund_and_settle(addr: &str, rtm: f64) -> String {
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

/// `regtest mine-tx <txid>`: waits for the IS lock, mines the block, retries
/// through the 3 s / 601 s fallback paths, dies if the tx stays unmined.
fn mine_tx(txid: &str) {
    let out = xtask_regtest("mine-tx", &[txid]);
    if !out.status.success() {
        panic!(
            "regtest mine-tx {txid} failed:\n{}{}",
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

/// `regtest mine <n>`: n empty blocks (maturity advance; the mempool is
/// empty by then).
fn mine_blocks(n: u32) {
    let out = xtask_regtest("mine", &[&n.to_string()]);
    if !out.status.success() {
        panic!("regtest mine {n} failed:\n{}", tail(&out.stderr, 10));
    }
    mark(&format!("mined {n} block(s)"));
}

/// One `regtest rpc` passthrough (node0 = the faucet/controller), stdout as
/// text (pretty JSON).
fn rpc(node: &str, method: &str, extra: &[&str]) -> String {
    let mut args = vec![node, method];
    args.extend_from_slice(extra);
    let out = xtask_regtest("rpc", &args);
    if !out.status.success() {
        panic!(
            "regtest rpc {node} {method} failed:\n{}",
            tail(&out.stderr, 10)
        );
    }
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A fresh faucet address (`getnewaddress` on node0) — the plain send's
/// destination (a "harness address": the wallet's payment lands in the
/// faucet's wallet).
fn faucet_address() -> String {
    let out = rpc("0", "getnewaddress", &[]);
    let t = out.trim();
    let t = t
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(t);
    let t = t.trim();
    assert!(!t.is_empty(), "getnewaddress returned nothing:\n{out}");
    t.to_string()
}

/// Wait until `txid` is in node0's mempool (the harness saw the wallet's
/// P2P broadcast). Display-order hex == the Core RPC format, so the
/// `Txid::Display` text matches `getrawmempool` verbatim.
fn wait_mempool_contains(txid: &str, what: &str) {
    let end = Instant::now() + Duration::from_secs(60);
    let mut last = String::new();
    loop {
        if Instant::now() >= end {
            panic!("{what}: {txid} not in node0's mempool after 60 s:\n{last}");
        }
        let m = rpc("0", "getrawmempool", &[]);
        if m.contains(txid) {
            mark(&format!(
                "{what}: {txid} is in node0's mempool (the harness saw it)"
            ));
            return;
        }
        last = m;
        std::thread::sleep(Duration::from_millis(250));
    }
}

// ---------------------------------------------------------------------------
// the door: real `Core` calls, teed results (the event-loop hop cannot run —
// the testing backend has no event loop, so the wiring's
// `invoke_from_event_loop` closures never fire; the test applies the SAME
// results with the wiring's own public functions)

struct LiveDoor {
    inner: send::CoreDoor,
    drafts: mpsc::Sender<DraftResult>,
    confirms: mpsc::Sender<ConfirmResult>,
}

type DraftResult = Result<Draft, CoreError>;
type ConfirmResult = Result<Txid, CoreError>;

impl LiveDoor {
    fn new(
        handle: CoreHandle,
    ) -> (
        Arc<Self>,
        mpsc::Receiver<DraftResult>,
        mpsc::Receiver<ConfirmResult>,
    ) {
        let (dt, dr) = mpsc::channel();
        let (ct, cr) = mpsc::channel();
        (
            Arc::new(Self {
                inner: send::CoreDoor::new(handle),
                drafts: dt,
                confirms: ct,
            }),
            dr,
            cr,
        )
    }
}

impl send::ReviewDoor for LiveDoor {
    fn draft_send(
        &self,
        req: SendRequest,
        on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
        let tx = self.drafts.clone();
        self.inner.draft_send(
            req,
            Box::new(move |res| {
                let _ = tx.send(res.clone());
                on_done(res);
            }),
        );
    }

    fn draft_asset_send(
        &self,
        req: AssetSendRequest,
        on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
        let tx = self.drafts.clone();
        self.inner.draft_asset_send(
            req,
            Box::new(move |res| {
                let _ = tx.send(res.clone());
                on_done(res);
            }),
        );
    }

    fn confirm(
        &self,
        id: DraftId,
        password: SecretString,
        on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
    ) {
        let tx = self.confirms.clone();
        self.inner.confirm(
            id,
            password,
            Box::new(move |res| {
                let _ = tx.send(res.clone());
                on_done(res);
            }),
        );
    }
}

/// Wait for one teed door result, pumping the app meanwhile.
fn wait_door_result<T: Clone>(
    rx: &mpsc::Receiver<Result<T, CoreError>>,
    label: &str,
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    send_vm: Option<&Mutex<send::SendVm>>,
    deadline: Duration,
) -> Result<T, CoreError> {
    let end = Instant::now() + deadline;
    loop {
        if let Ok(res) = rx.try_recv() {
            return res;
        }
        pump.pass(app, vm, send_vm);
        if Instant::now() >= end {
            panic!(
                "{label}: no result within {deadline:?} (snapshot: {})",
                snapshot_line_probe()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A diagnostic snapshot line from the LAST global handle — the door waits
/// run before a handle exists in scope at the panic site, so keep one.
static LAST_SNAPSHOT: Mutex<Option<String>> = Mutex::new(None);

fn snapshot_line_probe() -> String {
    LAST_SNAPSHOT
        .lock()
        .expect("last snapshot lock")
        .clone()
        .unwrap_or_else(|| "<no snapshot taken yet>".to_string())
}

/// Pump a few passes and refresh the diagnostic snapshot (called at the top
/// of the wait loops that need the probe).
fn note_snapshot(handle: &CoreHandle) {
    *LAST_SNAPSHOT.lock().expect("last snapshot lock") = Some(snapshot_line(handle));
}

// ---------------------------------------------------------------------------
// door-result application (the wiring's own public functions)

/// Apply a form-draft result (the `wire_next_review` event-loop body).
fn apply_plain_draft_res(
    app: &Rc<rl_gui::App>,
    send_vm: &Arc<Mutex<send::SendVm>>,
    review: &Arc<Mutex<send::ReviewVm>>,
    res: Result<Draft, CoreError>,
) {
    let mut sg = send_vm.lock().expect("send vm lock");
    let mut rg = review.lock().expect("review vm lock");
    send::apply_plain_draft(app, &mut sg, &mut rg, res, false);
}

/// Apply a future-rebuild draft result (the `wire_review` event-loop body).
fn apply_draft_result_res(
    app: &Rc<rl_gui::App>,
    review: &Arc<Mutex<send::ReviewVm>>,
    res: Result<Draft, CoreError>,
) {
    let mut rg = review.lock().expect("review vm lock");
    send::apply_draft_result(app, &mut rg, res, false);
}

/// Apply a confirm result (the `wire_review` event-loop body: finish + the
/// form un-busies).
fn apply_confirm_res(
    app: &Rc<rl_gui::App>,
    send_vm: &Arc<Mutex<send::SendVm>>,
    review: &Arc<Mutex<send::ReviewVm>>,
    res: Result<Txid, CoreError>,
) {
    let mut rg = review.lock().expect("review vm lock");
    send::finish_confirm(app, &mut rg, res, false);
    drop(rg);
    let mut sg = send_vm.lock().expect("send vm lock");
    sg.end_draft();
}

/// Wait until the form's Next is enabled (the spendable balance landed and
/// the filled fields validate).
fn wait_next_enabled(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    send_vm: &Mutex<send::SendVm>,
    deadline: Duration,
) {
    let end = Instant::now() + deadline;
    loop {
        pump.pass(app, vm, Some(send_vm));
        if find(app, "Next").accessible_enabled().unwrap_or(false) {
            return;
        }
        if Instant::now() >= end {
            let g = app.global::<rl_gui::SendForm>();
            panic!(
                "Next never enabled within {deadline:?} (spendable={:?} addr-err={:?} amt-err={:?})",
                g.get_spendable_text(),
                g.get_address_error(),
                g.get_amount_error(),
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The activity row for `txid` (badge status, badge label, title).
fn activity_row(app: &rl_gui::App, txid: &str) -> Option<(rl_gui::BadgeStatus, String, String)> {
    let model = app.global::<rl_gui::Activity>().get_rows();
    for i in 0..model.row_count() {
        let r = model.row_data(i)?;
        if r.txid.as_str() == txid {
            return Some((
                r.badge_status,
                r.badge_label.as_str().to_owned(),
                r.title.as_str().to_owned(),
            ));
        }
    }
    None
}

/// Wait until the activity row for `txid` shows `want` (the badge the
/// screen renders — PLAN §6.3 wording).
fn wait_activity_badge(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    send_vm: Option<&Mutex<send::SendVm>>,
    txid: &str,
    want: rl_gui::BadgeStatus,
    deadline: Duration,
) -> String {
    let end = Instant::now() + deadline;
    let mut last = String::new();
    loop {
        if Instant::now() >= end {
            panic!("activity row {txid} never reached {want:?} within {deadline:?} (last: {last})");
        }
        pump.pass(app, vm, send_vm);
        match activity_row(app, txid) {
            Some((status, label, title)) => {
                last = format!("{status:?} {label:?} {title:?}");
                if status == want {
                    mark(&format!("activity {txid}: {last}"));
                    return label;
                }
            }
            None => last = "<row not loaded yet>".to_string(),
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The incoming section's countdown texts. A future sent to our OWN
/// address is an `Incoming` row (P6-FUT-1: the lock coin pays one of our
/// own addresses — the utxo path), so the self-future's lifecycle is
/// walked here; the Outgoing section lists futures sent for other
/// addresses only.
fn incoming_countdowns(app: &rl_gui::App) -> Vec<String> {
    let model = app.global::<rl_gui::Futures>().get_incoming();
    (0..model.row_count())
        .filter_map(|i| model.row_data(i).map(|r| r.countdown.as_str().to_owned()))
        .collect()
}

/// Wait until one incoming row's countdown satisfies `pred`.
fn wait_incoming_countdown(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    send_vm: Option<&Mutex<send::SendVm>>,
    what: &str,
    deadline: Duration,
    pred: impl Fn(&str) -> bool,
) -> String {
    let end = Instant::now() + deadline;
    let mut last = Vec::new();
    loop {
        if Instant::now() >= end {
            panic!("futures incoming never showed {what} within {deadline:?} (last: {last:?})");
        }
        pump.pass(app, vm, send_vm);
        last = incoming_countdowns(app);
        if let Some(found) = last.iter().find(|t| pred(t)) {
            mark(&format!(
                "futures incoming: {what} → {found:?} (all: {last:?})"
            ));
            return found.clone();
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

// ---------------------------------------------------------------------------
// the phase

/// One child process: create the wallet through the UI, fund it, then the
/// plain send (form → sheet → confirm → harness sees it → Activity
/// Pending → Confirmed → Final) and the future send (expander → rebuild →
/// confirm → Locked on Home → the countdown lifecycle on Futures).
fn send_phase(dir: &Path) {
    let connect = read_p2p_ports().unwrap_or_else(|e| panic!("harness ports: {e}"));

    // ── core#1: the wallet is created through the UI ──
    let handle = start_core(dir.to_path_buf(), connect.clone());
    wait_steady_before_ui(&handle, "send core#1");
    let (app, appvm) = fresh_app(&handle, Screen::OnboardingCreate);
    let pump = Pumped::start(&handle);
    ui_create_wallet(&app, &appvm, &pump);
    mark("send: UI create done; stopping core#1");
    handle.stop();

    // ── core#2: a clean startup scan of the created wallet ──
    let handle = start_core(dir.to_path_buf(), connect);
    wait_steady_before_ui(&handle, "send core#2");
    let (app, appvm) = fresh_app(&handle, Screen::Home);
    let pump = Pumped::start(&handle);
    note_snapshot(&handle);

    // Fund the wallet.
    let addr = receive_address(&handle);
    let addr_s = addr.display(&Params::REGTEST).to_string();
    let faucet = faucet_address();
    mark(&format!("funding {addr_s} (faucet {faucet})"));
    fund_and_settle(&addr_s, FUND_RTM);
    wait_home_confirmed(&app, &appvm, &pump, &handle, FUND_RTM, BALANCE_WAIT);
    mark(&format!(
        "Home shows {:.2} RTM (locked {:.2})",
        home_rtm(&app),
        locked_rtm(&app)
    ));

    // ── unlock: a clean startup scan leaves the wallet locked; the lock
    // screen drives `Core::unlock` (the field two-way binds the global the
    // VM reads at press) ──
    navigate(&app, &appvm, &pump, None, Screen::Lock);
    assert_eq!(
        app.get_route_mirror(),
        Screen::Lock.discriminant(),
        "the lock screen shows"
    );
    ElementHandle::find_by_accessible_label(app.as_ref(), "Password")
        .next()
        .expect("the lock password field")
        .set_accessible_value(PASSWORD);
    pump.pass(&app, &appvm, None); // the two-way binding lands the password
    find(&app, "Unlock").mock_single_click(PointerEventButton::Left);
    mark("send: Unlock pressed (Core::unlock in flight)");
    pump_until(&app, &appvm, &pump, None, Duration::from_secs(60), |v| {
        v.route() == Screen::Home
    });
    mark("send: wallet unlocked (back on Home)");

    // ── the send flow wiring (the production bootstrap shape) ──
    let send_vm: Arc<Mutex<send::SendVm>> = Arc::new(Mutex::new(send::SendVm::new(Chain::Regtest)));
    // The sheet's base request must be the form's request (the test fills
    // exactly this): the future rebuild re-uses the sheet's stored request.
    let plain_req = SendRequest {
        to: Address::parse(&faucet, &Params::REGTEST)
            .unwrap_or_else(|e| panic!("faucet address parse: {e}")),
        amount: SendAmount::Sats(SEND_SATS),
        label: Some("harness".to_string()),
        fee_rate_sats_per_vb: None, // Normal preset → the wallet default
        future: None,
    };
    let review: Arc<Mutex<send::ReviewVm>> =
        Arc::new(Mutex::new(send::ReviewVm::new(plain_req, Chain::Regtest)));
    let (door, drafts, confirms) = LiveDoor::new(handle.clone());
    // The wiring takes the shared VMs as Arcs and the door through its
    // trait object (the ui_send_review.rs setup pattern). `send::wire`
    // (the form-field callbacks, Rc-based) is the app bootstrap's job;
    // without an event loop here the field edits would not reach the VM
    // anyway, so the test fills the VM directly (the headless tests'
    // pattern) and clicks Next through the real `wire_next_review`
    // handler.
    let door_dyn: Arc<dyn send::ReviewDoor> = door.clone();
    // P5-FX-010 retarget: `wire_next_review` takes the app VM for the
    // sheet-open marker; this test drives the result through
    // `apply_confirm_res` / `apply_plain_draft` directly (no event loop),
    // so `None` keeps the direct-route path it asserts.
    send::wire_next_review(&app, &send_vm, &review, &door_dyn, None);
    send::wire_review(&app, &review, &send_vm, &door_dyn, Some(&appvm));

    // ── PLAIN send: form → sheet → confirm ──
    navigate(&app, &appvm, &pump, Some(&*send_vm), Screen::Send);
    // Fill the form through the VM (the field-edit callbacks are the app
    // bootstrap's; here `build_request` reads exactly this): the VM is
    // the single source of truth for the sheet behind Next.
    {
        let mut g = send_vm.lock().expect("send vm lock");
        assert_eq!(g.set_address(&faucet), "", "the faucet address is valid");
        g.set_amount("1");
        g.set_label("harness");
        send::sync(&app, &mut g);
    }
    wait_next_enabled(&app, &appvm, &pump, &send_vm, Duration::from_secs(60));
    find(&app, "Next").mock_single_click(PointerEventButton::Left);
    mark("send: Next pressed (the draft is in flight)");
    let res = wait_door_result(
        &drafts,
        "plain draft",
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        Duration::from_secs(60),
    );
    match &res {
        Ok(d) => mark(&format!(
            "plain draft: miner fee {} sats ({} warnings)",
            d.miner_fee_sats,
            d.warnings.len()
        )),
        Err(e) => panic!("plain draft failed: {e}"),
    }
    apply_plain_draft_res(&app, &send_vm, &review, res);
    assert_eq!(
        app.get_route_mirror(),
        Screen::SendReview.discriminant(),
        "the sheet opened (route 10)"
    );
    assert!(
        find(&app, "Review send").is_valid(),
        "the sheet's title renders"
    );
    assert!(
        find(&app, &format!("{faucet} 1 RTM")).is_valid(),
        "the output row shows the destination and amount"
    );

    find(&app, "Password").set_accessible_value(PASSWORD);
    find(&app, "Confirm and send").mock_single_click(PointerEventButton::Left);
    mark("send: Confirm pressed (broadcast in flight)");
    let res = wait_door_result(
        &confirms,
        "plain confirm",
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        Duration::from_secs(60),
    );
    let txid1 = match &res {
        Ok(t) => t.to_string(),
        Err(e) => panic!("plain confirm failed: {e}"),
    };
    apply_confirm_res(&app, &send_vm, &review, res);
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "confirm navigates home"
    );
    assert_eq!(
        app.get_toast_message(),
        format!("Sent {}…{}", &txid1[..8], &txid1[txid1.len() - 8..]),
        "the toast carries the txid (first 8…last 8, P5-FX-010)"
    );
    mark(&format!("plain send confirmed: {txid1}"));

    // The harness sees it (node0's mempool), then Activity: Pending.
    wait_mempool_contains(&txid1, "the plain send");
    navigate(&app, &appvm, &pump, Some(&*send_vm), Screen::Activity);
    wait_activity_badge(
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        &txid1,
        rl_gui::BadgeStatus::Pending,
        Duration::from_secs(60),
    );

    // Mine it (NO settle yet): the row goes Confirmed 1.
    mine_tx(&txid1);
    let label = wait_activity_badge(
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        &txid1,
        rl_gui::BadgeStatus::Confirmed,
        Duration::from_secs(120),
    );
    assert_eq!(label, "1", "the badge carries the confirmation count");

    // Finalize it: the Final rule (ledger `on_tip`) is depth ≥ 6 with the
    // PoW frontier covering the 6th confirmation (or a ChainLock at/above
    // the tx's height — which the live wallet learns only through a
    // re-scan, and `settle` is a no-op while the standing quorum covers
    // the tip). Six blocks past the confirmation reach it through the
    // confirmed chain.
    mine_blocks(6);
    // P5-A3-F1: the tip events carry the PoW frontier; the ledger flips the
    // row Confirmed → Final at depth 6, and that flip now emits a
    // `TxChanged`, so the badge reaches Final with no filter toggle — the
    // documented gap this card closes (pre-fix the badge stayed Confirmed:
    // the `Tip` event carried no txid and `apply_page`'s dedupe kept the
    // first-seen summary).
    wait_activity_badge(
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        &txid1,
        rl_gui::BadgeStatus::Final,
        Duration::from_secs(120),
    );

    // ── FUTURE send: the expander rebuild, then confirm ──
    // A NEW sheet VM with this flow's request as its base (the sheet keeps
    // its stored request as the rebuild base — the bootstrap would make it
    // per-flow too). Re-wiring replaces the last registration (last wins).
    let future_req = SendRequest {
        to: Address::parse(&addr_s, &Params::REGTEST)
            .unwrap_or_else(|e| panic!("own address parse: {e}")),
        amount: SendAmount::Sats(SEND_SATS),
        label: Some("future".to_string()),
        fee_rate_sats_per_vb: None,
        future: None,
    };
    let review: Arc<Mutex<send::ReviewVm>> =
        Arc::new(Mutex::new(send::ReviewVm::new(future_req, Chain::Regtest)));
    send::wire_review(&app, &review, &send_vm, &door_dyn, Some(&appvm));
    send::wire_next_review(&app, &send_vm, &review, &door_dyn, None);

    navigate(&app, &appvm, &pump, Some(&*send_vm), Screen::Send);
    {
        let mut g = send_vm.lock().expect("send vm lock");
        assert_eq!(
            g.set_address(&addr_s),
            "",
            "the wallet's own address is valid"
        );
        g.set_amount("1");
        g.set_label("future");
        send::sync(&app, &mut g);
    }
    wait_next_enabled(&app, &appvm, &pump, &send_vm, Duration::from_secs(60));
    find(&app, "Next").mock_single_click(PointerEventButton::Left);
    let res = wait_door_result(
        &drafts,
        "future base draft",
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        Duration::from_secs(60),
    );
    match &res {
        Ok(d) => mark(&format!(
            "future base draft: miner fee {} sats ({} warnings)",
            d.miner_fee_sats,
            d.warnings.len()
        )),
        Err(e) => panic!("future base draft failed: {e}"),
    }
    apply_plain_draft_res(&app, &send_vm, &review, res);
    assert_eq!(
        app.get_route_mirror(),
        Screen::SendReview.discriminant(),
        "the sheet opened (route 10)"
    );

    // "Make this a Future": the expander, N blocks, Build.
    find(&app, "Make this a Future").mock_single_click(PointerEventButton::Left);
    find(&app, "Unlock after (blocks)").set_accessible_value(MATURITY_N.to_string());
    // KitField reports on Enter/press, not per keystroke: hand the global
    // the text the way Enter would (the ui_send_review.rs pattern).
    app.global::<rl_gui::SendReview>()
        .invoke_blocks_edited(MATURITY_N.to_string().into());
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        pump.pass(&app, &appvm, Some(&*send_vm));
        if find(&app, "Build future send")
            .accessible_enabled()
            .unwrap_or(false)
        {
            break;
        }
        if Instant::now() >= end {
            panic!(
                "Build future send never enabled (future error: {:?})",
                app.global::<rl_gui::SendReview>().get_future_error()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    find(&app, "Build future send").mock_single_click(PointerEventButton::Left);
    let res = wait_door_result(
        &drafts,
        "future rebuild",
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        Duration::from_secs(60),
    );
    match &res {
        Ok(d) => mark(&format!(
            "future rebuild: miner fee {} sats, special fee {:?} sats",
            d.miner_fee_sats, d.special_fee_sats
        )),
        Err(e) => panic!("future rebuild failed: {e}"),
    }
    apply_draft_result_res(&app, &review, res);
    assert_eq!(
        app.get_route_mirror(),
        Screen::SendReviewFuture.discriminant(),
        "the future sheet opened (route 11)"
    );
    assert!(
        find(&app, "Review future send").is_valid(),
        "the future title renders"
    );
    {
        let v = review.lock().expect("review vm lock");
        assert!(v.is_future(), "the sheet knows it is a future");
        assert!(
            v.special_fee_text().is_some(),
            "the special (future) fee renders"
        );
        assert!(!v.lock_line_text().is_empty(), "the lock line renders");
        mark(&format!("lock line: {}", v.lock_line_text()));
    }

    // The future sheet's expanded expander (maturity field, build button,
    // lock line, special fee) makes the shared panel taller than the test
    // window's Flickable viewport, scrolling its password field + Confirm
    // button below the fold — `find_by_accessible_label` (visible-only)
    // can't reach them there (the plain sheet fits, its expander stays
    // collapsed). Drive the confirm through the SendReview global instead
    // (the ui_send_review.rs:491 pattern): the handler reads the password
    // from the global at press, so no DOM element is needed.
    app.global::<rl_gui::SendReview>()
        .set_password(PASSWORD.into());
    app.global::<rl_gui::SendReview>().invoke_confirm_pressed();
    mark("send: future Confirm pressed (broadcast in flight)");
    let res = wait_door_result(
        &confirms,
        "future confirm",
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        Duration::from_secs(60),
    );
    let txid2 = match &res {
        Ok(t) => t.to_string(),
        Err(e) => panic!("future confirm failed: {e}"),
    };
    apply_confirm_res(&app, &send_vm, &review, res);
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "confirm navigates home"
    );
    assert_eq!(
        app.get_toast_message(),
        format!("Sent {}…{}", &txid2[..8], &txid2[txid2.len() - 8..]),
        "the toast carries the txid (first 8…last 8, P5-FX-010)"
    );
    mark(&format!("future send confirmed: {txid2}"));

    wait_mempool_contains(&txid2, "the future send");
    mine_tx(&txid2);
    settle();
    note_snapshot(&handle);

    // Home: the locked balance appears (the coin is confirmed, not
    // mature; the available dropped from ~9 to ~8 RTM, fees aside —
    // `locked >= 0.99` is what disambiguates it from the pre-send state).
    let end = Instant::now() + Duration::from_secs(120);
    loop {
        pump.pass(&app, &appvm, Some(&*send_vm));
        let locked = locked_rtm(&app);
        let available = home_rtm(&app);
        if locked >= 0.99 && available < 9.0 {
            mark(&format!(
                "Home: locked {locked} RTM, available {available} RTM"
            ));
            break;
        }
        if Instant::now() >= end {
            panic!(
                "Home never showed the locked balance within 120 s \
                 (locked={locked}, available={available}, core: {})",
                snapshot_line(&handle)
            );
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    // Futures: the countdown lifecycle. Confirmed at height H (the tip after
    // the mine + settle):
    //   tip H     → "in 3 blocks"
    //   tip H+1   → "in 2 blocks"
    //   tip H+2   → "in 1 block" — one block left (the card's "1 block
    //               left": maturity needs depth 3, i.e. N−1 = 2 blocks past
    //               confirmation; `future_mature` fires at exactly this tip)
    //   re-fetch  → the `spendable` flag surfaces → "Spendable"
    navigate(&app, &appvm, &pump, Some(&*send_vm), Screen::Futures);
    wait_incoming_countdown(
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        "in N blocks",
        Duration::from_secs(120),
        |t| t == "in 3 blocks",
    );
    mine_blocks(1);
    wait_incoming_countdown(
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        "one block to go (in 2 blocks)",
        Duration::from_secs(120),
        |t| t == "in 2 blocks",
    );
    mine_blocks(1);
    wait_incoming_countdown(
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        "1 block left",
        Duration::from_secs(120),
        // At tip H+2 the ledger is ALREADY mature (depth 3 ≥ 3); the cached
        // lock row still says "in 1 block" until a fresh fetch flips the
        // flag — either text proves the tip reached the maturity boundary.
        |t| t == "in 1 block" || t == "Spendable",
    );
    // Re-enter the screen: `enter_futures` re-fetches the locks and the
    // mature flag lands.
    navigate(&app, &appvm, &pump, Some(&*send_vm), Screen::Home);
    navigate(&app, &appvm, &pump, Some(&*send_vm), Screen::Futures);
    wait_incoming_countdown(
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        "Spendable (N−1 blocks past confirmation)",
        Duration::from_secs(120),
        |t| t == "Spendable",
    );

    mark("send phase: done (plain + future sends end-to-end)");
    let _ = &appvm;
}

// ---------------------------------------------------------------------------
// the test

#[test]
fn send_live_plain_and_future() {
    init_no_event_loop();

    // CHILD mode: the parent re-executed this binary for the phase
    // (`RL_SEND_PHASE` set; the harness is already up). Run it, exit with
    // its outcome (a failure panics → non-zero exit).
    if let Ok(p) = std::env::var("RL_SEND_PHASE") {
        let phase: u8 = p.parse().unwrap_or_default();
        let dir = PathBuf::from(std::env::var("RL_SEND_DIR").unwrap_or_default());
        assert_eq!(phase, 1, "unknown RL_SEND_PHASE {phase}");
        send_phase(&dir);
        return;
    }

    // PARENT mode: bring the harness up (decision 2: down at the end / on
    // any panic), run the phase child, take it down.
    let connect = match bring_up() {
        Some(ports) => ports,
        None => return,
    };
    let _guard = HarnessDown;

    let dir = temp_dir("send-phase");
    let exe = std::env::current_exe().unwrap_or_else(|e| panic!("current exe: {e}"));
    let out = Command::new(exe)
        .arg("send_live_plain_and_future")
        .arg("--exact")
        .arg("--nocapture")
        .env("RL_SEND_PHASE", "1")
        .env("RL_SEND_DIR", &dir)
        .output()
        .unwrap_or_else(|e| panic!("spawn the phase child: {e}"));
    if !out.status.success() {
        // Full child logs to files (the trace runs long); the panic names
        // the paths so the operator reads them directly.
        let so = std::env::temp_dir().join("rl-gui-send-live-child.stdout.log");
        let se = std::env::temp_dir().join("rl-gui-send-live-child.stderr.log");
        let _ = std::fs::write(&so, &out.stdout);
        let _ = std::fs::write(&se, &out.stderr);
        panic!(
            "send phase failed (exit {:?}); FULL child logs: {} and {}\n--- child stdout (tail) ---\n{}\n--- child stderr (tail) ---\n{}",
            out.status.code(),
            so.display(),
            se.display(),
            tail(&out.stdout, 60),
            tail(&out.stderr, 60)
        );
    }
    let _ = connect;
    mark("send live: green (harness down by the guard)");
}
