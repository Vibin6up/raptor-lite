//! ASSETS LIVE e2e (P5-A4-2): create, mint and send an asset on the regtest
//! harness; the UI wallet shows it and can send it back.
//!
//! One child process (the test binary re-executes itself with
//! `RL_ASSET_PHASE` set), mirroring `ui_send_live.rs`:
//!
//! 1. A fresh wallet created THROUGH the UI (the onboarding form), funded
//!    10 RTM by the harness (`fund` + `mine-tx` + `settle`).
//! 2. On the harness (faucet node): `create-asset` (decimals 4) +
//!    `mint-asset` + `send-asset 25` to the wallet's receive address,
//!    mined and settled. Regtest assets have an EMPTY `referenceHash`
//!    (regtest has no IPFS), so the preview can only reach its not-a-CID
//!    terminal state.
//! 3. While NO Core holds the wallet DB (between core#1 and core#2): seed
//!    the `verified` `asset_meta` row (direct SQL, the `e2e_assets.rs`
//!    ~446 stand-in for the resolver — regtest has no Electrum server, so
//!    the resolver can't verify there; mainnet-ro covers the real
//!    resolver, P4F-5). `draft_asset_send` refuses to spend an asset
//!    whose decimals are not verified, so without the row the send below
//!    would be refused.
//! 4. The wallet (a clean core#2 scan) shows the row VERIFIED on the
//!    Assets screen; a row tap opens the detail, where the REAL-Core IPFS
//!    preview pipeline reaches its TERMINAL state — never "loading" and
//!    never "consent". P5-A4-F1: the reference hash now comes from the
//!    seeded VERIFIED metadata row (the ledger decode is gone — spec 06
//!    keeps the creating tx only for own-created assets, which made the
//!    old lookup error for every RECEIVED asset). The seeded row carries
//!    the regtest asset's empty `referenceHash`, which is not a CID, so
//!    regtest's terminal is "no-preview" (`NotACid`). The consent path is
//!    unreachable live (no CID ever parses here) and is headless-tested
//!    in `ui_assets.rs`.
//! 5. The asset is sent BACK through the detail's form (address + amount)
//!    → the SAME review sheet as the plain send flow (route 10) → password
//!    → Confirm and send → the toast carries the txid and the harness sees
//!    it in node0's mempool.
//!
//! The testing backend has NO event loop (`init_no_event_loop`): the
//! review sheet's confirm closure hops through `invoke_from_event_loop`,
//! which can't run here, so [`LiveDoor`] tees the confirm result into a
//! channel and the test applies it with the SAME public functions the
//! closure would call (`send::finish_confirm`, the asset sheet's
//! `ReviewSheetClosed` marker through the VM's result channel, the form's
//! `end_draft`). The asset DRAFT needs no tee: production posts its
//! result on the VM's result channel (`VmResult::AssetDraft`), which the
//! pump applies. Every `Core` call underneath stays real: the asset
//! draft, the confirm, the P2P broadcast, the sync, and the preview
//! pipeline (settings gate → CID parse → outcome, decoded off the Slint
//! thread on the Core runtime).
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
use rl_core::api::{CoreConfig, CoreError, DraftId, SecretString};
use rl_core::driver::LiveDriver;
use rl_core::{Address, Chain, Params, Txid};
use rl_gui::core_handle::CoreHandle;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm, assets, send};
use slint::ComponentHandle;
use slint::Model;
use slint::platform::{Key, PointerEventButton, WindowEvent};

/// The vault password shared by the wallet this test creates (a test
/// constant, never printed — closed lane).
const PASSWORD: &str = "asset-live-9";
/// Funding amount (RTM) for the created wallet.
const FUND_RTM: f64 = 10.0;
/// The asset quantity the faucet sends to the wallet (whole units; the
/// asset uses decimals 4, plain digits are a valid amount).
const ASSET_QTY: &str = "25";
/// The quantity the UI sends back to the faucet (in the asset's units).
const SEND_BACK: &str = "5";
/// How long a live balance may take to converge (header sync + the
/// IS-locked funding tx).
const BALANCE_WAIT: Duration = Duration::from_secs(240);

// ---------------------------------------------------------------------------
// harness plumbing (the ui_send_live.rs shape)

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from("."))
}

/// `cargo xtask regtest <args…>` from the repo root.
fn xtask_regtest(args: &[&str]) -> Output {
    let mut cargo = vec!["run", "-q", "-p", "xtask", "--", "regtest"];
    cargo.extend_from_slice(args);
    Command::new("cargo")
        .args(&cargo)
        .current_dir(repo_root())
        .output()
        .unwrap_or_else(|e| panic!("spawn cargo xtask regtest {args:?}: {e}"))
}

/// The env json `regtest up` writes (faucet + nodes + ports).
fn env_path() -> PathBuf {
    repo_root().join("tools/regtest/regtest-env.json")
}

/// Bring the harness up (idempotent: `up` tears down any existing env first)
/// and return the node P2P ports. `None` → the harness could not come up;
/// the caller prints `E2E-SKIP:` and passes (decision 2).
fn bring_up() -> Option<Vec<(String, u16)>> {
    let up = xtask_regtest(&["up"]);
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
            let _ = xtask_regtest(&["down"]);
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
/// mid-test panic (card decision 3: `regtest down` at the end).
struct HarnessDown;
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

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let p = std::env::temp_dir().join(format!(
        "rl-gui-asset-live-{tag}-{}-{nanos}",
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
    /// does). `send_vm` feeds the plain send form its spendable balance the
    /// production bootstrap would; this flow drives only the ASSET form
    /// (which needs no spendable line), so the tests pass `None`.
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

/// An element by its accessible label (the headless assets tests' `find`).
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
/// ui_onboarding_live.rs `wait_steady_before_ui`; the cold-env warm-up).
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
    // threshold, so the narrow-window top bar now shows and narrows the
    // asset-detail Flickable column, pushing the send form below the fold
    // (the testing backend yields only visible elements) — an explicit
    // 1024x900 keeps it in the initial fold.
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
    fill_id_fields(app, "live-asset");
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
/// deadline).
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
/// on Home).
fn fund_and_settle(addr: &str, rtm: f64) {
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
fn settle() {
    let out = xtask_regtest(&["settle"]);
    if !out.status.success() {
        panic!("regtest settle failed:\n{}", tail(&out.stderr, 10));
    }
    mark("settled (ChainLock up to the tip)");
}

/// One `regtest rpc` passthrough (`rpc <node-index> <method> [json-args…]`),
/// node0 = the faucet/controller; stdout as text (pretty JSON).
fn rpc(node: &str, method: &str, extra: &[&str]) -> String {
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

/// A fresh faucet address (`getnewaddress` on node0) — the send-back's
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
// the harness ASSET verbs (the faucet node mints; the wallet's address is
// the destination — the e2e_assets.rs verb shape)

/// The last `txid=<64 hex>` in an asset-verb output (bare or dict forms).
fn parse_txid(out: &str) -> String {
    let marker = "txid=";
    let pos = out
        .rfind(marker)
        .unwrap_or_else(|| panic!("no txid= marker in asset-verb output:\n{out}"));
    let rest = &out[pos + marker.len()..];
    let mut runs: Vec<(usize, usize)> = Vec::new(); // (byte start, len)
    let mut start: Option<usize> = None;
    for (i, ch) in rest.char_indices() {
        if ch.is_ascii_hexdigit() {
            if start.is_none() {
                start = Some(i);
            }
        } else if let Some(s) = start.take() {
            runs.push((s, i - s));
        }
    }
    if let Some(s) = start {
        runs.push((s, rest.len() - s));
    }
    for (s, len) in runs.into_iter().rev() {
        if len >= 64 {
            return rest[s..s + 64].to_string();
        }
    }
    panic!("no 64-char txid after txid= in asset-verb output:\n{out}");
}

/// `create-asset NAME [opts…]` → the creating txid (the faucet mints the
/// asset; regtest assets carry an EMPTY `referenceHash`).
fn create_asset(name: &str, opts: &[&str]) -> String {
    let mut verb = vec!["create-asset", name];
    verb.extend_from_slice(opts);
    let out = xtask_regtest(&verb);
    let s = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() || !s.contains("create-asset ok") {
        panic!(
            "create-asset {name} {opts:?} failed:\n{s}\n{}",
            tail(&out.stderr, 10)
        );
    }
    let id = parse_txid(&s);
    mark(&format!("created asset {name} (txid {id})"));
    id
}

/// `mint-asset ASSETID`: mint the distribution `amount` to the faucet.
fn mint_asset(asset_id: &str) {
    let out = xtask_regtest(&["mint-asset", asset_id]);
    let s = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() || !s.contains("mint-asset ok") {
        panic!(
            "mint-asset {asset_id} failed:\n{s}\n{}",
            tail(&out.stderr, 10)
        );
    }
    mark(&format!("minted {asset_id} to the faucet"));
}

/// `send-asset ASSETID QTY ADDRESS` → the send txid.
fn send_asset(asset_id: &str, qty: &str, addr: &str) -> String {
    let out = xtask_regtest(&["send-asset", asset_id, qty, addr]);
    let s = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() || !s.contains("send-asset ok") {
        panic!(
            "send-asset {asset_id} {qty} {addr} failed:\n{s}\n{}",
            tail(&out.stderr, 10)
        );
    }
    parse_txid(&s)
}

/// Write a `verified` `asset_meta` row into the wallet DB (python3 + its
/// stdlib sqlite3 — rl-gui's dev deps are closed). THE RESOLVER'S STAND-IN:
/// regtest has no Electrum server, so the resolver can't verify there — the
/// test writes the same `verified` row the resolver's rung 2 would have
/// written (the `e2e_assets.rs` ~446 shape); mainnet-ro covers the real
/// resolver (P4F-5). `draft_asset_send` refuses to spend an asset whose
/// decimals are not verified (spec 06 §3.6), so without this row the
/// send-back below would be refused. Runs only while no Core holds the DB
/// open (core#1 is stopped by the time this runs).
fn seed_verified_meta(dir: &Path, asset_id: &str, name: &str, decimals: u8) {
    let db = dir
        .join("regtest")
        .join("wallets")
        .join("live-asset.sqlite");
    assert!(
        db.is_file(),
        "the wallet DB must exist before the seed: {}",
        db.display()
    );
    // The values ride argv, not the script text: the asset id and name come
    // from RPC output, and passing them as arguments keeps every quote out
    // of the embedded Python one-liner.
    let script = r#"
import sqlite3, sys
db, aid, name, dec = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
conn = sqlite3.connect(db)
sql = (
    "INSERT INTO asset_meta (asset_id, name, decimals, is_unique, reference_hash, source) "
    "VALUES (?, ?, ?, 0, '', 'verified') ON CONFLICT (asset_id) DO UPDATE SET "
    "name = excluded.name, decimals = excluded.decimals, "
    "is_unique = excluded.is_unique, source = excluded.source"
)
conn.execute(sql, (aid, name, dec))
conn.commit()
conn.close()
"#;
    let out = std::process::Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(db.to_str().expect("the db path is unicode"))
        .arg(asset_id)
        .arg(name)
        .arg(decimals.to_string())
        .output()
        .unwrap_or_else(|e| panic!("python3 not available for the asset_meta seed: {e}"));
    assert!(
        out.status.success(),
        "asset_meta seed failed (db {}):\n{}",
        db.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    mark(&format!(
        "seeded the verified asset_meta row for {asset_id}"
    ));
}

// ---------------------------------------------------------------------------
// the door: real `Core` calls, the confirm result teed (the event-loop hop
// cannot run — the testing backend has no event loop, so the sheet's
// confirm closure never fires; the test applies the SAME result with the
// closure's own public functions). The asset DRAFT needs no tee: its
// result lands on the VM's result channel (the production path), which the
// pump applies.

type ConfirmResult = Result<Txid, CoreError>;

struct LiveDoor {
    inner: send::CoreDoor,
    confirms: mpsc::Sender<ConfirmResult>,
}

impl LiveDoor {
    fn new(handle: CoreHandle) -> (Arc<Self>, mpsc::Receiver<ConfirmResult>) {
        let (ct, cr) = mpsc::channel();
        (
            Arc::new(Self {
                inner: send::CoreDoor::new(handle),
                confirms: ct,
            }),
            cr,
        )
    }
}

impl send::ReviewDoor for LiveDoor {
    fn draft_send(
        &self,
        req: rl_core::api::SendRequest,
        on_done: Box<dyn FnOnce(Result<rl_core::api::Draft, CoreError>) + Send + 'static>,
    ) {
        self.inner.draft_send(req, on_done);
    }

    fn draft_asset_send(
        &self,
        req: rl_core::api::AssetSendRequest,
        on_done: Box<dyn FnOnce(Result<rl_core::api::Draft, CoreError>) + Send + 'static>,
    ) {
        self.inner.draft_asset_send(req, on_done);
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

/// Refresh the diagnostic snapshot (called at the top of the wait loops).
fn note_snapshot(handle: &CoreHandle) {
    *LAST_SNAPSHOT.lock().expect("last snapshot lock") = Some(snapshot_line(handle));
}

/// Wait for one teed confirm result, pumping the app meanwhile.
fn wait_confirm(
    rx: &mpsc::Receiver<ConfirmResult>,
    label: &str,
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    deadline: Duration,
) -> ConfirmResult {
    let end = Instant::now() + deadline;
    loop {
        if let Ok(res) = rx.try_recv() {
            return res;
        }
        pump.pass(app, vm, None);
        if Instant::now() >= end {
            panic!(
                "{label}: no result within {deadline:?} (snapshot: {})",
                snapshot_line_probe()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Apply a confirm result (the `wire_review` event-loop body — the testing
/// backend has no event loop, so the test applies it here): finish + the
/// asset sheet's `ReviewSheetClosed` marker through the VM's result
/// channel (the closure's job for an ASSET sheet) + the form un-busies.
fn apply_confirm_res(
    app: &Rc<rl_gui::App>,
    appvm: &Rc<Mutex<AppVm>>,
    send_vm: &Arc<Mutex<send::SendVm>>,
    review: &Arc<Mutex<send::ReviewVm>>,
    res: ConfirmResult,
) {
    let asset_sheet = {
        let mut rg = review.lock().expect("review vm lock");
        let asset_sheet = rg.is_asset();
        send::finish_confirm(app, &mut rg, res, false);
        asset_sheet
    };
    if asset_sheet {
        let tx = appvm.lock().expect("vm lock").results_sender();
        let _ = tx.send(rl_gui::vm::VmResult::ReviewSheetClosed);
    }
    let mut sg = send_vm.lock().expect("send vm lock");
    sg.end_draft();
}

/// Wait until the router shows `want` (pumping the app meanwhile).
fn wait_for_route(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    want: Screen,
    deadline: Duration,
    what: &str,
) {
    let end = Instant::now() + deadline;
    loop {
        pump.pass(app, vm, None);
        if app.get_route_mirror() == want.discriminant() {
            mark(&format!("{what}: route is now {want:?}"));
            return;
        }
        if Instant::now() >= end {
            panic!(
                "{what}: route never reached {want:?} within {deadline:?} (snapshot: {})",
                snapshot_line_probe()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The asset row for `name` on the Assets screen:
/// `(amount, ranges, unverified)`.
fn asset_row(app: &rl_gui::App, name: &str) -> Option<(String, String, bool)> {
    let model = app.global::<rl_gui::Assets>().get_rows();
    for i in 0..model.row_count() {
        let r = model.row_data(i)?;
        if r.name.as_str() == name {
            return Some((
                r.amount.as_str().to_owned(),
                r.ranges.as_str().to_owned(),
                r.unverified,
            ));
        }
    }
    None
}

/// Wait until the asset row for `name` renders VERIFIED (the seeded row —
/// the amount in the asset's units, no unverified badge).
fn wait_asset_row(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    name: &str,
    deadline: Duration,
) -> (String, String, bool) {
    let end = Instant::now() + deadline;
    let mut last = String::new();
    loop {
        if Instant::now() >= end {
            panic!("asset row {name} never verified within {deadline:?} (last: {last})");
        }
        pump.pass(app, vm, None);
        match asset_row(app, name) {
            Some((amount, ranges, unverified)) => {
                last = format!("{amount} {ranges} unverified={unverified}");
                if !unverified {
                    mark(&format!("asset row {name} verified: {last}"));
                    return (amount, ranges, unverified);
                }
            }
            None => last = "<row not loaded yet>".to_string(),
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Wait until the detail screen's preview LEAVES every non-terminal state
/// (returning the terminal word it landed on). The terminal set is
/// everything except "loading" and "consent": "disabled" (previews off),
/// "no-preview" (`NotACid`), "failed", or a rendered image. The regtest
/// asset lands at "failed" — see the file header.
fn wait_preview_terminal(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    deadline: Duration,
) -> String {
    let end = Instant::now() + deadline;
    let mut last = String::new();
    loop {
        if Instant::now() >= end {
            panic!(
                "preview never reached a terminal state within {deadline:?} \
                 (last: {last:?} — stuck in a non-terminal state)"
            );
        }
        pump.pass(app, vm, None);
        let s = app.global::<rl_gui::AssetDetail>().get_preview_state();
        last = s.as_str().to_owned();
        if last != "loading" && last != "consent" {
            mark(&format!("preview reached its terminal state: {last:?}"));
            return last;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Wait until the detail screen's Send button is enabled (the filled form
/// validates against the verified metadata).
fn wait_send_enabled(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    deadline: Duration,
) {
    let end = Instant::now() + deadline;
    loop {
        pump.pass(app, vm, None);
        if find(app, "Send").accessible_enabled().unwrap_or(false) {
            return;
        }
        if Instant::now() >= end {
            let g = app.global::<rl_gui::AssetDetail>();
            panic!(
                "Send never enabled within {deadline:?} (addr-err={:?} amt-err={:?} \
                 ready={} busy={})",
                g.get_address_error(),
                g.get_amount_error(),
                g.get_send_ready(),
                g.get_send_busy()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

// ---------------------------------------------------------------------------
// the phase

/// One child process: create the wallet through the UI, build the harness
/// asset (create + mint + send 25 to the wallet, mined), seed the verified
/// metadata row between the two Cores, then — on the clean core#2 scan —
/// show the row VERIFIED, open the detail (the REAL preview pipeline
/// reaches its terminal state) and send the asset back through the SAME
/// review sheet as the plain send flow (form → sheet → confirm → the
/// harness sees the tx in node0's mempool).
fn asset_phase(dir: &Path) {
    let connect = read_p2p_ports().unwrap_or_else(|e| panic!("harness ports: {e}"));

    // ── core#1: the wallet is created through the UI ──
    let handle = start_core(dir.to_path_buf(), connect.clone());
    wait_steady_before_ui(&handle, "asset core#1");
    let (app, appvm) = fresh_app(&handle, Screen::OnboardingCreate);
    let pump = Pumped::start(&handle);
    ui_create_wallet(&app, &appvm, &pump);
    mark("asset: UI create done; grabbing the receive address, stopping core#1");
    let addr = receive_address(&handle);
    let addr_s = addr.display(&Params::REGTEST).to_string();
    handle.stop();

    // ── the harness asset (no Core involved): create + mint + send to the
    // wallet's address, mined and settled. Regtest assets carry an EMPTY
    // referenceHash — the preview's not-a-CID terminal state is the only
    // reachable one there (mainnet-ro covers a real CID, P4F-5). ──
    // The name is suffixed with the PID: the harness persists between runs
    // and Core rejects a duplicate asset name (the e2e_assets.rs convention).
    let pid = std::process::id();
    let asset_name = format!("ALIVE{pid}");
    let asset_id = create_asset(&asset_name, &["--decimals", "4"]);
    mint_asset(&asset_id);
    let asset_txid = send_asset(&asset_id, ASSET_QTY, &addr_s);
    mark(&format!(
        "sent {ASSET_QTY} {asset_name} to {addr_s} (txid {asset_txid}); mining"
    ));
    mine_tx(&asset_txid);
    settle();

    // ── the verified metadata row (DB closed: core#1 stopped) ──
    seed_verified_meta(dir, &asset_id, &asset_name, 4);

    // ── core#2: a clean startup scan of the created wallet ──
    let handle = start_core(dir.to_path_buf(), connect);
    wait_steady_before_ui(&handle, "asset core#2");
    let (app, appvm) = fresh_app(&handle, Screen::Home);
    let pump = Pumped::start(&handle);
    // The persistent harness chain grows across runs. Once its tip passes
    // the 720-block hidden-tx catch-up window, core#2's startup scan emits
    // the one-shot catch-up WARNING a few steady rounds AFTER the sync
    // already reports steady (gap = tip − wallet floor > 720). It lands in
    // the VM's toast queue; once on screen it would OVERWRITE the confirm's
    // "Sent <txid>" toast, which the send flow shows directly (outside the
    // queue — send.rs `finish_confirm`). Drain any such toast before
    // starting the flow so the confirm's toast is uncontended (Escape
    // dismisses a shown toast — priority 1, no back-stack pop yet here).
    // While tip ≤ 720 the gap can't exceed the window, so no warning comes
    // and the drain is skipped.
    if snapshot_once(&handle).tip_height > 720 {
        let drain_end = Instant::now() + Duration::from_secs(25);
        let mut seen_toast = false;
        let mut quiet_since = Instant::now();
        loop {
            pump.pass(&app, &appvm, None);
            if app.get_toast_visible() {
                seen_toast = true;
                quiet_since = Instant::now();
                appvm.lock().expect("vm lock").escape();
            }
            if seen_toast && quiet_since.elapsed() >= Duration::from_secs(5) {
                break; // the one-shot warning is out
            }
            if Instant::now() >= drain_end {
                break; // none came
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    // The production bootstrap reads gui.toml and tells the VMs the chain
    // (main.rs: `set_gui_settings(cfg.network, …)`): the asset send form
    // validates its address against the chain's params — without this the
    // form stays on the Mainnet default and rejects the regtest faucet
    // address.
    {
        let mut v = appvm.lock().expect("vm lock");
        v.set_gui_settings(Chain::Regtest, false);
    }
    note_snapshot(&handle);

    // The production bootstrap (src/main.rs, in main's order): the send
    // wiring with the teed door, the asset send wiring, and the IPFS
    // preview wiring with the REAL door (the process CoreHandle).
    let (door, confirms) = LiveDoor::new(handle.clone());
    let door_dyn: Arc<dyn send::ReviewDoor> = door.clone();
    let (send_vm, review) = vm::wire_send(&app, Chain::Regtest, door_dyn.clone(), Some(&appvm));
    {
        let mut v = appvm.lock().expect("vm lock");
        v.set_asset_review(review.clone());
    }
    assets::wire_asset_send(&app, &appvm, &review, &door_dyn);
    let preview_door: Arc<dyn assets::PreviewDoor> =
        Arc::new(assets::AssetCoreDoor::new(handle.clone()));
    {
        let mut v = appvm.lock().expect("vm lock");
        v.set_preview_door(preview_door.clone());
    }
    assets::wire_asset_preview(&app, &appvm, &preview_door);

    // Fund the wallet.
    let faucet = faucet_address();
    mark(&format!("funding {addr_s} (faucet {faucet})"));
    fund_and_settle(&addr_s, FUND_RTM);
    wait_home_confirmed(&app, &appvm, &pump, &handle, FUND_RTM, BALANCE_WAIT);
    mark(&format!("Home shows {:.2} RTM", home_rtm(&app)));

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
    mark("asset: Unlock pressed (Core::unlock in flight)");
    pump_until(&app, &appvm, &pump, None, Duration::from_secs(60), |v| {
        v.route() == Screen::Home
    });
    mark("asset: wallet unlocked (back on Home)");

    // ── the Assets screen: the row renders VERIFIED ──
    navigate(&app, &appvm, &pump, None, Screen::Assets);
    let (amount, ranges, unverified) =
        wait_asset_row(&app, &appvm, &pump, &asset_name, Duration::from_secs(120));
    assert_eq!(amount, ASSET_QTY, "the amount in the asset's units");
    assert!(ranges.is_empty(), "a fungible hold has no unique ranges");
    assert!(!unverified, "the seeded row verifies the metadata");

    // ── a row tap opens the detail: the REAL preview pipeline runs ──
    find(&app, "Open asset details").mock_single_click(PointerEventButton::Left);
    wait_for_route(
        &app,
        &appvm,
        &pump,
        Screen::AssetDetail,
        Duration::from_secs(30),
        "the row tap",
    );
    assert_eq!(
        app.global::<rl_gui::AssetDetail>().get_status().as_str(),
        "Verified",
        "the detail shows the verified status"
    );
    // The REAL-Core preview pipeline must reach a TERMINAL state. P5-A4-F1:
    // the reference hash now comes from the seeded VERIFIED metadata row,
    // which carries the regtest asset's EMPTY referenceHash (regtest
    // NewAssets carry none — mainnet-ro covers a real CID, P4F-5): the CID
    // parse refuses it, so the terminal state is "no-preview". Never
    // "loading", never "consent" (see the file header; the consent path
    // is headless-tested).
    let state = wait_preview_terminal(&app, &appvm, &pump, Duration::from_secs(60));
    assert_eq!(
        state, "no-preview",
        "the empty referenceHash is not a CID: the terminal state is \"no-preview\""
    );

    // ── send the asset back: form → sheet → confirm ──
    find(&app, "Address").set_accessible_value(&faucet);
    pump.pass(&app, &appvm, None); // the two-way binding reaches the VM
    find(&app, &format!("Amount ({asset_name})")).set_accessible_value(SEND_BACK);
    pump.pass(&app, &appvm, None);
    wait_send_enabled(&app, &appvm, &pump, Duration::from_secs(60));
    find(&app, "Send").mock_single_click(PointerEventButton::Left);
    mark("asset: Send pressed (draft_asset_send in flight)");
    wait_for_route(
        &app,
        &appvm,
        &pump,
        Screen::SendReview,
        Duration::from_secs(60),
        "the asset draft",
    );
    {
        let r = review.lock().expect("review vm lock");
        assert!(r.is_asset(), "the sheet context is an asset draft");
        assert_eq!(
            r.asset_request().map(|q| q.amount),
            // 5 units on the COIN grid (10^8 base per unit; decimals 4
            // constrains the fractional places only).
            Some(500_000_000),
            "the request carries the typed amount"
        );
    }

    find(&app, "Password").set_accessible_value(PASSWORD);
    pump.pass(&app, &appvm, None); // the two-way binding lands the password
    find(&app, "Confirm and send").mock_single_click(PointerEventButton::Left);
    mark("asset: Confirm pressed (broadcast in flight)");
    let res = wait_confirm(
        &confirms,
        "asset confirm",
        &app,
        &appvm,
        &pump,
        Duration::from_secs(60),
    );
    let txid = match &res {
        Ok(t) => t.to_string(),
        Err(e) => panic!("asset confirm failed: {e}"),
    };
    apply_confirm_res(&app, &appvm, &send_vm, &review, res);
    pump.pass(&app, &appvm, None); // the ReviewSheetClosed marker lands
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "confirm navigates home"
    );
    // The confirm's "Sent <txid>" toast is shown directly by the send flow
    // (send.rs `finish_confirm`), outside the VM's toast queue — so a stray
    // queued toast landing while it is on screen overwrites it. The scan's
    // one-shot catch-up warning (drained above) is the only such source in
    // this flow; if one still appears, dismiss it (Escape, priority 1) and
    // keep pumping until the "Sent" one is on screen. P5-FX-010: it shows
    // the txid as first 8…last 8.
    let want = format!("Sent {}…{}", &txid[..8], &txid[txid.len() - 8..]);
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        pump.pass(&app, &appvm, None);
        let msg = app.get_toast_message();
        if msg == want {
            break;
        }
        if app.get_toast_visible() && !msg.is_empty() {
            appvm.lock().expect("vm lock").escape();
        }
        if Instant::now() >= end {
            panic!("the toast never showed {want:?} (last: {msg:?})");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    mark(&format!("asset send-back confirmed: {txid}"));

    // The harness sees it (node0's mempool) — the wallet's P2P broadcast
    // landed.
    wait_mempool_contains(&txid, "the asset send-back");

    mark("asset phase: done (create/mint/send → UI shows it → sent back)");
    let _ = &appvm;
    let _ = send_vm;
}

// ---------------------------------------------------------------------------
// the test

#[test]
fn asset_live() {
    init_no_event_loop();

    // CHILD mode: the parent re-executed this binary for the phase
    // (`RL_ASSET_PHASE` set; the harness is already up). Run it, exit with
    // its outcome (a failure panics → non-zero exit).
    if let Ok(p) = std::env::var("RL_ASSET_PHASE") {
        let phase: u8 = p.parse().unwrap_or_default();
        let dir = PathBuf::from(std::env::var("RL_ASSET_DIR").unwrap_or_default());
        assert_eq!(phase, 1, "unknown RL_ASSET_PHASE {phase}");
        asset_phase(&dir);
        return;
    }

    // PARENT mode: bring the harness up (decision 2: down at the end / on
    // any panic), run the phase child, take it down.
    let connect = match bring_up() {
        Some(ports) => ports,
        None => return,
    };
    let _guard = HarnessDown;

    let dir = temp_dir("asset-phase");
    let exe = std::env::current_exe().unwrap_or_else(|e| panic!("current exe: {e}"));
    let out = Command::new(exe)
        .arg("asset_live")
        .arg("--exact")
        .arg("--nocapture")
        .env("RL_ASSET_PHASE", "1")
        .env("RL_ASSET_DIR", &dir)
        .output()
        .unwrap_or_else(|e| panic!("spawn the phase child: {e}"));
    if !out.status.success() {
        // Full child logs to files (the trace runs long); the panic names
        // the paths so the operator reads them directly.
        let so = std::env::temp_dir().join("rl-gui-asset-live-child.stdout.log");
        let se = std::env::temp_dir().join("rl-gui-asset-live-child.stderr.log");
        let _ = std::fs::write(&so, &out.stdout);
        let _ = std::fs::write(&se, &out.stderr);
        panic!(
            "asset phase failed (exit {:?}); FULL child logs: {} and {}\n--- child stdout (tail) ---\n{}\n--- child stderr (tail) ---\n{}",
            out.status.code(),
            so.display(),
            se.display(),
            tail(&out.stdout, 60),
            tail(&out.stderr, 60)
        );
    }
    let _ = connect;
    mark("asset live: green (harness down by the guard)");
}
