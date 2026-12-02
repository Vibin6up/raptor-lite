//! Shared LIVE-test harness plumbing for the rl-gui UI live e2e binaries
//! (`ui_send_live`, `ui_assets_live`). Each such binary includes this module
//! (`mod support;`) and pulls these helpers in (`use support::*;`), so the
//! regtest harness plumbing — bring-up/tear-down, the per-phase event pump,
//! the `Core` bootstrap, and the fund-and-settle faucet flow — is written
//! ONCE instead of copied per file.
//!
//! Canonical reconciliations the two files' copies had drifted apart on:
//!
//! * `xtask_regtest` takes the full argument list after the `regtest` verb
//!   (`&["fund", addr, amt]`) — the more general of the two old shapes.
//! * `temp_dir(kind, tag)` takes a `kind` prefix (`"send"` / `"asset"`) plus
//!   a tag, so each flow's scratch dir keeps its distinct name.
//! * `fund_and_settle` returns the funded txid (a caller that doesn't need it
//!   simply drops it).
//! * `fill_id_fields` / `ui_create_wallet` take the wallet name and the vault
//!   password as arguments — each test uses its own password and name tag.
//!
//! P6-V01 (Fable 010): the module also carries the real-input helpers
//! (`input::type_into`, `input::type_append`, `input::click` — type and
//! click through the controls, never around them); the `it` binary includes it for those.
//! P6-V02 adds `input::click_disabled` (a user's click on a control that
//! must be off) and `input::paste_into` (Ctrl+V, the way a URI arrives).
//! P6-X54 adds `input::clear_toasts_over` and `input::user_click` (a toast
//! chip over a control takes its click: the live tests click it away
//! first); `ui_onboarding_live` and `bootstrap` include the module for those.
//!
//! The including binary's crate-root `#![allow(clippy::expect_used,
//! clippy::unwrap_used)]` covers this module (it is part of that crate), so
//! the `.expect`/`.unwrap` below are fine in test code.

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

use i_slint_backend_testing::ElementHandle;
use rl_core::api::{CoreConfig, CoreError};
use rl_core::driver::LiveDriver;
use rl_core::{Address, Chain, Txid};
use rl_gui::core_handle::CoreHandle;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm, send};
use slint::ComponentHandle;
use slint::platform::{Key, PointerEventButton, WindowEvent};

// ---------------------------------------------------------------------------
// harness plumbing

/// The repo root (this crate is `crates/rl-gui`; two levels up).
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from("."))
}

/// `cargo xtask regtest <args…>` from the repo root.
pub fn xtask_regtest(args: &[&str]) -> Output {
    let mut cargo = vec!["run", "-q", "-p", "xtask", "--", "regtest"];
    cargo.extend_from_slice(args);
    Command::new("cargo")
        .args(&cargo)
        .current_dir(repo_root())
        .output()
        .unwrap_or_else(|e| panic!("spawn cargo xtask regtest {args:?}: {e}"))
}

/// The env json `regtest up` writes (faucet + nodes + ports).
pub fn env_path() -> PathBuf {
    repo_root().join("tools/regtest/regtest-env.json")
}

/// Bring the harness up (idempotent: `up` tears down any existing env first)
/// and return the node P2P ports. `None` → the harness could not come up;
/// the caller prints `E2E-SKIP:` and passes (decision 2).
pub fn bring_up() -> Option<Vec<(String, u16)>> {
    let up = xtask_regtest(&["up"]);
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
            let _ = xtask_regtest(&["down"]);
            None
        }
    }
}

/// Parse the `"p2p_port": <n>` values (in order) out of the env json without
/// a JSON dependency (rl-gui's deps are closed).
pub fn read_p2p_ports() -> Result<Vec<(String, u16)>, String> {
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

/// The last `lines` of a byte buffer, as text (for a failure tail).
pub fn tail(bytes: &[u8], lines: usize) -> String {
    let s = String::from_utf8_lossy(bytes).into_owned();
    let mut v: Vec<&str> = s.lines().rev().take(lines).collect();
    v.reverse();
    v.join("\n")
}

/// Takes the harness down when dropped — covers both normal return and a
/// mid-test panic (card decision 2: `regtest down` at the end).
pub struct HarnessDown;
impl Drop for HarnessDown {
    fn drop(&mut self) {
        let out = xtask_regtest(&["down"]);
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

/// A per-run scratch dir named `rl-gui-<kind>-live-<tag>-<pid>-<nanos>`
/// (created if absent).
pub fn temp_dir(kind: &str, tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let p = std::env::temp_dir().join(format!(
        "rl-gui-{kind}-live-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&p).unwrap_or_else(|e| panic!("test temp dir: {e}"));
    p
}

/// A regtest `CoreConfig` rooted at `data_dir` (the wallet DB lives under
/// `<data_dir>/regtest/wallets/`).
pub fn regtest_cfg(data_dir: PathBuf) -> CoreConfig {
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

/// A `[t]` wall-clock mark to the stderr trace.
pub fn mark(msg: &str) {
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
pub struct Pumped {
    rx: mpsc::Receiver<rl_gui::events::UiFlush>,
}

impl Pumped {
    /// Spawn the pump on the handle's current event bus.
    pub fn start(handle: &CoreHandle) -> Self {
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
    /// does), and — when a `send_vm` is wired — feed the send form its
    /// spendable balance the production bootstrap would: `confirmed +
    /// unconfirmed` sats (the future-locked bucket is reserved, never
    /// spendable). Pass `None` for a flow that drives no send form.
    pub fn drain(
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
    pub fn pass(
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

/// Dispatch a key press to the app window (the testing backend has no event
/// loop, so the test drives focus/navigation directly).
pub fn key(app: &Rc<rl_gui::App>, k: Key) {
    app.window()
        .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
}

/// A stand-in for the system file dialog's answer (P6-X165): the picked path
/// lands in `OnboardingImport.dump-path`, as the dialog's callback writes it
/// (P6-X145). Here because click-rule 2 allows global writes only in helper
/// modules; there is no element to click for a native dialog.
#[allow(dead_code)]
pub fn answer_file_dialog(app: &rl_gui::App, path: &str) {
    app.global::<rl_gui::OnboardingImport>()
        .set_dump_path(slint::SharedString::from(path));
}

/// An element by its accessible label (the headless send tests' `find`).
pub fn find(app: &rl_gui::App, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app, label)
        .next()
        .unwrap_or_else(|| panic!("no element with accessible label {label:?}"))
}

/// The available balance in RTM shown on Home (`available-text`).
pub fn home_rtm(app: &rl_gui::App) -> f64 {
    let t = app.global::<rl_gui::Home>().get_available_text();
    let num = t.as_str().split_whitespace().next().unwrap_or("0");
    num.parse::<f64>().unwrap_or(0.0)
}

/// A one-shot snapshot (blocks on the callback).
pub fn snapshot_once(handle: &CoreHandle) -> rl_core::api::Snapshot {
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
pub fn confirmed_sats(handle: &CoreHandle) -> u64 {
    snapshot_once(handle).balances.confirmed_sats
}

/// A one-line snapshot (sync phase + heights + peers + balances), for the
/// diagnostics.
pub fn snapshot_line(handle: &CoreHandle) -> String {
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
pub fn wait_steady_before_ui(handle: &CoreHandle, label: &str) {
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
pub fn wait_home_confirmed(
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
pub fn fresh_app(handle: &CoreHandle, screen: Screen) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    // P5-FX-002a: the default test window (480x693) is below the 720 px rail
    // threshold, so the narrow-window top bar shows and narrows the content
    // column, pushing the form below the fold (the testing backend yields
    // only visible elements) — an explicit 1024x900 keeps everything in the
    // initial fold, as in the headless form tests.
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
pub fn start_core(dir: PathBuf, connect: Vec<(String, u16)>) -> CoreHandle {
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
pub fn receive_address(handle: &CoreHandle) -> Address {
    let (tx, rx) = mpsc::channel::<Result<Address, CoreError>>();
    handle.receive_address(None, move |r| {
        let _ = tx.send(r);
    });
    rx.recv()
        .unwrap_or_else(|e| panic!("receive_address channel closed: {e}"))
        .unwrap_or_else(|e| panic!("receive_address: {e}"))
}

/// Fill name / vault password / confirm from the onboarding form.
pub fn fill_id_fields(app: &Rc<rl_gui::App>, name: &str, password: &str) {
    ElementHandle::find_by_accessible_label(app.as_ref(), "Wallet name")
        .next()
        .expect("the name field")
        .set_accessible_value(name);
    ElementHandle::find_by_accessible_label(app.as_ref(), "Vault password")
        .next()
        .expect("the password field")
        .set_accessible_value(password);
    ElementHandle::find_by_accessible_label(app.as_ref(), "Repeat the password")
        .next()
        .expect("the confirm field")
        .set_accessible_value(password);
}

/// Create a wallet through the UI (the ui_onboarding_live phase-create
/// shape): name/password → Create → words → "I wrote them down" → verify the
/// three named positions → the services screen (P5-FX-002a item 5: the
/// create flow ends there, like import). Returns the words (never printed).
pub fn ui_create_wallet(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    name: &str,
    password: &str,
) -> Vec<String> {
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
    fill_id_fields(app, name, password);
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
pub fn pump_until(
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
pub fn navigate(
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

/// The route an unlock or a page button sets, without a pump (the caller
/// settles): for tests with no Core behind the VM (P6-X110).
#[allow(dead_code)]
pub fn route_to(vm: &Mutex<AppVm>, screen: Screen) {
    vm.lock().expect("vm lock").navigate(screen);
}

/// The sync bar at a percent no sync line gives (a first scan starts at
/// 25 %): for its width alone (P6-X110).
#[allow(dead_code)]
pub fn set_bar_percent(app: &rl_gui::App, percent: i32) {
    app.global::<rl_gui::Home>().set_bar_percent(percent);
}

/// Fund `addr` from the harness faucet, mine the payment (`mine-tx`: waits
/// for the IS lock), settle the ChainLock up to the tip (the coin is final
/// on Home). Returns the funded txid.
pub fn fund_and_settle(addr: &str, rtm: f64) -> String {
    let amt = format!("{rtm}");
    let out = xtask_regtest(&["fund", addr, &amt]);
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
pub fn fund_txid(stdout: &[u8]) -> String {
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
pub fn mine_tx(txid: &str) {
    let out = xtask_regtest(&["mine-tx", txid]);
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
pub fn settle() {
    let out = xtask_regtest(&["settle"]);
    if !out.status.success() {
        panic!("regtest settle failed:\n{}", tail(&out.stderr, 10));
    }
    mark("settled (ChainLock up to the tip)");
}

/// One `regtest rpc` passthrough (node0 = the faucet/controller), stdout as
/// text (pretty JSON).
pub fn rpc(node: &str, method: &str, extra: &[&str]) -> String {
    let mut args = vec!["rpc", node, method];
    args.extend_from_slice(extra);
    let out = xtask_regtest(&args);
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
pub fn faucet_address() -> String {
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
pub fn wait_mempool_contains(txid: &str, what: &str) {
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
// input through the real controls (P6-V01, Fable 010)
//
// `set_accessible_value` and `invoke_*` on a screen global go AROUND the
// control: the first never assigned the box's own text (so a one-way
// binding the first real keystroke removes stayed intact — Fable 001), the
// second supplies a wire the screen may not have (Fable 006). These helpers
// act like a user: a pointer click on an element that must be visible and
// enabled, and key events through the window into the focused `TextInput`
// (the testing backend routes `WindowEvent::KeyPressed` to the focus item;
// `TextInput` inserts the text and fires `edited`, exactly as for a real
// keyboard). The live binaries that include this module drive no typing,
// hence the module-scoped allow.

#[allow(dead_code)]
pub mod input {
    use i_slint_backend_testing::{ElementHandle, ElementRoot};
    use slint::ComponentHandle;
    use slint::SharedString;
    use slint::platform::{Key, PointerEventButton, WindowEvent};

    /// Assert that `el` can take a user action: it still exists, it is still
    /// visible (the testing backend yields only visible elements — the
    /// element is found again by its label at the same place), it is
    /// enabled, and its centre lies inside the window (a click there
    /// reaches it).
    pub fn assert_actionable<C: ComponentHandle>(c: &C, el: &ElementHandle) {
        let name = format!("{:?}", el.accessible_label());
        assert!(el.is_valid(), "{name}: the element is gone");
        let label = el.accessible_label().unwrap_or_default();
        let pos = el.absolute_position();
        let size = el.size();
        let found = c
            .root_element()
            .query_descendants()
            .match_predicate(move |e| {
                e.accessible_label().unwrap_or_default() == label
                    && e.absolute_position() == pos
                    && e.size() == size
            })
            .find_first();
        assert!(
            found.is_some(),
            "{name} is not visible: a user cannot click or type into it"
        );
        assert!(
            el.accessible_enabled() != Some(false),
            "{name} is disabled: a user cannot act on it"
        );
        assert!(
            size.width > 0.0 && size.height > 0.0,
            "{name} has an empty box"
        );
        let win = c.window().size().to_logical(c.window().scale_factor());
        let cx = pos.x + size.width / 2.0;
        let cy = pos.y + size.height / 2.0;
        let inside = cx >= 0.0 && cy >= 0.0 && cx < win.width && cy < win.height;
        assert!(inside, "{name}: its centre is outside the window");
    }

    /// Click `el` the way a user does: assert it is visible and enabled
    /// first (a click on a disabled control fails the test instead of
    /// silently doing nothing — or, through the global, doing what no user
    /// can), then a pointer press + release at its centre.
    pub fn click<C: ComponentHandle>(c: &C, el: &ElementHandle) {
        assert_actionable(c, el);
        el.mock_single_click(PointerEventButton::Left);
    }

    /// P6-X54: a click on the toast chip closes the toast and goes nowhere
    /// else, and the testing backend runs no clock, so a toast raised in a
    /// live flow never times out (the app's 4 s dwell). "Few peers connected
    /// (2)" (the harness has two peers) sat over "Confirm and send" at
    /// 1024x900 and took the click: the confirm never ran ("plain confirm:
    /// no result within 60s", the X54 gate red). Before a click the test
    /// does what a user does: it clicks away each toast whose chip covers
    /// the control's centre (a no-op when none does).
    pub fn clear_toasts_over(app: &rl_gui::App, el: &ElementHandle, what: &str) {
        use i_slint_backend_testing::AccessibleRole;
        let pos = el.absolute_position();
        let size = el.size();
        let (cx, cy) = (pos.x + size.width / 2.0, pos.y + size.height / 2.0);
        for _ in 0..16 {
            if !app.get_toast_visible() {
                return;
            }
            let msg = app.get_toast_message().to_string();
            let m = msg.clone();
            let Some(chip) = app
                .root_element()
                .query_descendants()
                .match_predicate(move |e| {
                    e.accessible_role() == Some(AccessibleRole::ContentInfo)
                        && e.accessible_label().is_some_and(|l| l.as_str() == m)
                })
                .find_first()
            else {
                return;
            };
            let (p, z) = (chip.absolute_position(), chip.size());
            if !(cx >= p.x && cx <= p.x + z.width && cy >= p.y && cy <= p.y + z.height) {
                return;
            }
            super::mark(&format!(
                "{what}: the toast {msg:?} covers it: clicked away"
            ));
            click(app, &chip);
            slint::platform::update_timers_and_animations();
        }
        panic!("{what}: toasts keep covering it");
    }

    /// A user click on the control with this label (the first element that
    /// carries it), any toast over it clicked away first (P6-X54).
    pub fn user_click(app: &rl_gui::App, label: &str) {
        let el = super::find(app, label);
        clear_toasts_over(app, &el, label);
        click(app, &el);
    }

    /// One key press + release through the window (into the focus item).
    pub fn press_key<C: ComponentHandle>(c: &C, text: impl Into<SharedString>) {
        let text: SharedString = text.into();
        c.window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        c.window().dispatch_event(WindowEvent::KeyReleased { text });
    }

    /// Ctrl+`k` into the focus item (Ctrl+A select all, Ctrl+C, Ctrl+V).
    pub fn ctrl<C: ComponentHandle>(c: &C, k: &str) {
        c.window().dispatch_event(WindowEvent::KeyPressed {
            text: Key::Control.into(),
        });
        press_key(c, k);
        c.window().dispatch_event(WindowEvent::KeyReleased {
            text: Key::Control.into(),
        });
    }

    /// Type `text` character by character into the focus item (no
    /// focusing — the keys go wherever the focus is).
    pub fn type_keys_focused<C: ComponentHandle>(c: &C, text: &str) {
        for ch in text.chars() {
            press_key(c, ch.to_string());
        }
    }

    /// Replace the text of the input `el` by REAL typing: click it (it must
    /// be visible and enabled), select all, then type `text` one key at a
    /// time (an empty `text` deletes the selection with Backspace). Every
    /// key goes through the window like a keyboard's: the `TextInput`
    /// assigns its own text and fires `edited` per key.
    pub fn type_into<C: ComponentHandle>(c: &C, el: &ElementHandle, text: &str) {
        click(c, el);
        ctrl(c, "a");
        if text.is_empty() {
            press_key(c, Key::Backspace);
        } else {
            type_keys_focused(c, text);
        }
    }

    /// Append `text` to what the input `el` holds by real typing: click it,
    /// End, then one key per character. What the box held before stays in
    /// front — the way to prove what the box REALLY held (a box that
    /// silently kept an old text reports old + new).
    pub fn type_append<C: ComponentHandle>(c: &C, el: &ElementHandle, text: &str) {
        click(c, el);
        press_key(c, Key::End);
        type_keys_focused(c, text);
    }

    /// Press Backspace `n` times at the end of the input `el` (click, End).
    pub fn backspace_in<C: ComponentHandle>(c: &C, el: &ElementHandle, n: usize) {
        click(c, el);
        press_key(c, Key::End);
        for _ in 0..n {
            press_key(c, Key::Backspace);
        }
    }

    /// A user's click on a control that MUST be disabled (P6-V02, Fable 010
    /// item 3): assert the element reports disabled — naming it — then the
    /// same pointer press + release a user's click is. The test then checks
    /// that nothing happened. This replaces pressing a disabled button
    /// through its global's `invoke_*`, which runs a handler no user can
    /// reach.
    pub fn click_disabled<C: ComponentHandle>(_c: &C, el: &ElementHandle) {
        let name = format!("{:?}", el.accessible_label());
        assert!(el.is_valid(), "{name}: the element is gone");
        assert_eq!(
            el.accessible_enabled(),
            Some(false),
            "{name} is not disabled: click it with `click`"
        );
        el.mock_single_click(PointerEventButton::Left);
    }

    /// Paste `text` into the input `el` the way a user does (P6-V02): select
    /// its text and press Ctrl+V. The testing backend's clipboard is filled
    /// through a real box first — `via`: type `text`, select all, Ctrl+C,
    /// clear it again (`via` sees those two edits, as a scratch box would).
    /// A `raptoreum:` URI must arrive this way: typed one key at a time,
    /// the form parses the URI as soon as its address is complete and
    /// rewrites the box under the keys still to come.
    pub fn paste_into<C: ComponentHandle>(
        c: &C,
        via: &ElementHandle,
        el: &ElementHandle,
        text: &str,
    ) {
        type_into(c, via, text);
        ctrl(c, "a");
        ctrl(c, "c");
        type_into(c, via, "");
        click(c, el);
        ctrl(c, "a");
        ctrl(c, "v");
    }
}

// ---------------------------------------------------------------------------
// door-result diagnostics (shared shape: a confirm result is a Txid outcome)

/// A confirm outcome (the teed door's confirm receiver element).
pub type ConfirmResult = Result<Txid, CoreError>;

/// A diagnostic snapshot line from the LAST global handle — the door waits
/// run before a handle exists in scope at the panic site, so keep one.
pub static LAST_SNAPSHOT: Mutex<Option<String>> = Mutex::new(None);

/// The last noted snapshot line (or a placeholder if none yet).
pub fn snapshot_line_probe() -> String {
    LAST_SNAPSHOT
        .lock()
        .expect("last snapshot lock")
        .clone()
        .unwrap_or_else(|| "<no snapshot taken yet>".to_string())
}

/// Refresh the diagnostic snapshot (called at the top of the wait loops).
pub fn note_snapshot(handle: &CoreHandle) {
    *LAST_SNAPSHOT.lock().expect("last snapshot lock") = Some(snapshot_line(handle));
}
