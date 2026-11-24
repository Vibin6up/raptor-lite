//! raptor-lite GUI binary entry point (PLAN §4.5/§7.4, P5-A1-1; Fable 030).
//!
//! Everything after `gui.toml` now lives in [`rl_gui::bootstrap`] — one
//! bootstrap for the binary and the tests: it starts the live side on
//! `LiveDriver`'s plain threads (`spv_*` never inside tokio, PLAN §4.5),
//! builds the [`rl_gui::core_handle::CoreHandle`], the `App` and the theme,
//! the app VM, the send/asset/preview wiring, the event pump + initial
//! snapshot (≤ 10 flushes/s through [`rl_gui::events::spawn_pump`]), the 200 ms
//! tick and the close handler, and returns the [`rl_gui::bootstrap::RunningApp`]
//! that owns what must stay alive.
//!
//! The Slint event loop owns the main thread; nothing on it awaits or blocks
//! on `Core`. Closing the window stops the driver (it joins) and shuts
//! `Core` down within 5 s, else the process exits with a warning (PLAN §4.5).
//!
//! A START failure (a bad proxy or Electrum endpoint) does not exit with no
//! window: the start-failure window offers "Reset network settings" (gui.toml
//! rewritten without socks5/electrum, then start again) and "Quit" (Fable 005
//! item 4) — never a silent direct connection.
//!
//! `--smoke` (P6-W5c, Fable P5 028 item 5): a headless self-test the live
//! test drives. The software-renderer platform is installed (the ui_shots
//! shape — the testing backend is a dev-dependency and can't be linked into
//! a bin), the SAME `bootstrap` runs, and the create flow is driven through
//! the app's own wiring with the same VM calls the UI callbacks make
//! (welcome → create → words → verify → outbound services → Home). The
//! binary prints `SMOKE …` markers on stdout, reaches Home, waits for the
//! quit signal (a `smoke-quit` file in the data dir — stable Rust has no
//! signal API and the allowlist is closed, so the live test writes the file
//! instead of sending a signal), then stops through the normal close path
//! and exits 0.
//!
//! Windows (P6-M6, FINDINGS M6): a release build is a GUI-subsystem exe, so
//! no console window opens beside the app; its diagnostics go to
//! `<data dir>/logs/rl-gui.log` through a re-launched child (see the
//! `log_file` module for why and how). P6-V41b: a Linux release build logs
//! the same way (`~/.local/share/raptorlite/logs/rl-gui.log` by default).
//! Debug builds keep their console / terminal stderr.
//!
//! One copy per data folder (finding 012): `Core::start` (inside
//! `bootstrap`) takes the folder's lock, so in a release build only the
//! re-launched child — the process that runs the app — ever holds it. The parent only
//! resolves the data dir, opens the log and waits; it never starts a Core.
//! A second copy's child shows the "already running" window and exits
//! non-zero, and its parent exits with that code.
// A Windows release is a GUI-subsystem exe (no console, no stderr); every
// release build logs to the file (`log_file::logs_to_file`).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
#![forbid(unsafe_code)]

mod log_file;

use std::time::{Duration, Instant};

use rl_core::Chain;
use rl_gui::config::GuiConfig;
use rl_gui::events::UiFlush;
use slint::ComponentHandle;

/// True in the builds whose diagnostics go to the rotating log file: every
/// release build (the Windows GUI-subsystem exe has no stderr at all; a
/// Linux desktop launcher drops it — P6-V41b), so `main` re-launches itself
/// with stderr on the log file.
const LOGS_TO_FILE: bool = log_file::logs_to_file(cfg!(debug_assertions));

fn main() -> std::process::ExitCode {
    let marker = std::env::var_os(log_file::CHILD_MARKER);
    if log_file::wants_relaunch(LOGS_TO_FILE, marker.as_deref())
        && let Some(code) = relaunch_with_log()
    {
        // Codes above 255 (a crash status) become 1 here; the log's last
        // line records the full code.
        return u8::try_from(code)
            .map(std::process::ExitCode::from)
            .unwrap_or(std::process::ExitCode::FAILURE);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = if args.iter().any(|a| a == "--smoke") {
        run_smoke()
    } else {
        run()
    };
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("raptor-lite: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// P6-M6: run the app as a child of this process with its stderr on
/// `<data dir>/logs/rl-gui.log` (the data dir from the one shared resolver,
/// so the same one the app uses) and return its exit code. `None` when no
/// child started — the data dir, the exe path or the log was unavailable, or
/// the spawn failed — and the caller then runs the app in this process
/// without a log: the app always starts.
fn relaunch_with_log() -> Option<i32> {
    let data_dir = rl_gui::config::resolve_data_dir().ok()?;
    let exe = std::env::current_exe().ok()?;
    let cmd = log_file::child_command(&exe, std::env::args_os().skip(1));
    match log_file::run_child(cmd, &log_file::log_path(&data_dir), log_file::POLICY) {
        log_file::Relaunch::Exited(code) => Some(code),
        log_file::Relaunch::NotStarted => None,
    }
}

fn run() -> Result<(), String> {
    // The data dir FIRST (PLAN §4.6): `NoBaseDir` stays a plain error —
    // there is no path a start-failure window could show.
    let dir = rl_gui::config::resolve_data_dir().map_err(|e| e.to_string())?;
    // gui.toml (PLAN §4.6 `<data>/gui.toml`): a missing file or key means
    // the default; a DAMAGED file must never end the app silently (Fable
    // 052 — a Windows release has no console, stderr IS the log file): the
    // start-failure window (the settings kind) shows the error and the
    // user picks between "Start with default settings" (quarantine the
    // damaged file, load the default) and "Quit".
    let mut cfg = match rl_gui::config::GuiConfig::load(&dir) {
        Ok(cfg) => cfg,
        Err(e) => {
            let proxy = rl_gui::config::bad_config_mentions_proxy(&dir);
            let message = rl_gui::bootstrap::settings_failure_text(&e, proxy);
            // No file was loaded: pass the default config — the window
            // only needs its data dir (for the gui.toml path).
            let fallback = rl_gui::config::GuiConfig::defaults(dir.clone());
            let action = rl_gui::bootstrap::show_start_failure(
                &rl_gui::bootstrap::StartFailure::Settings { message, proxy },
                &fallback,
            )
            .map_err(|e| format!("start-failure window: {e}"))?;
            match action {
                rl_gui::bootstrap::StartFailureAction::StartDefaults => {
                    // "Start with default settings": rename the damaged
                    // file gui.toml.bad-YYYYMMDD-HHMMSS (never deleted,
                    // never overwritten) and load again — now missing →
                    // the default.
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    let moved = rl_gui::config::quarantine_bad_config(&dir, now)
                        .map_err(|e| format!("quarantine the damaged gui.toml: {e}"))?;
                    eprintln!("gui.toml could not be read; quarantined to {moved:?}");
                    rl_gui::config::GuiConfig::load(&dir).map_err(|e| e.to_string())?
                }
                // "Quit" (or a window close ends the loop with the default
                // Quit choice): the process exits cleanly. (Reset cannot
                // happen here: the settings window has no reset button.)
                rl_gui::bootstrap::StartFailureAction::Reset
                | rl_gui::bootstrap::StartFailureAction::Quit => return Ok(()),
            }
        }
    };

    loop {
        // Everything the app is running on (Fable 030): one bootstrap
        // shared with the tests — driver startup + pump, Core handle, App
        // + theme, app VM, send/asset/preview wiring, event pump + initial
        // snapshot, the 200 ms tick and the close handler. Same order,
        // initial route and messages as before.
        let running = match rl_gui::bootstrap::bootstrap(&cfg) {
            Ok(running) => running,
            Err(e) => {
                // Fable 005 (item 4): a start failure (a bad proxy or
                // Electrum endpoint) does NOT exit the app with no window —
                // the start-failure window shows the error and the
                // `gui.toml` path, and offers "Reset network settings"
                // (gui.toml written WITHOUT socks5/electrum, then start
                // again) and "Quit". Never connect direct silently: the
                // reset is an explicit user action (fail-closed, P4F-12).
                let action = rl_gui::bootstrap::show_start_failure(&e, &cfg)
                    .map_err(|e| format!("start-failure window: {e}"))?;
                // Finding 012: another copy runs on this data folder. The
                // window said so (Quit only); exit non-zero with the line in
                // the log — on Windows the waiting parent exits with this
                // child's code.
                if e == rl_gui::bootstrap::StartFailure::AlreadyRunning {
                    return Err(e.to_string());
                }
                match action {
                    rl_gui::bootstrap::StartFailureAction::Quit => return Ok(()),
                    rl_gui::bootstrap::StartFailureAction::Reset => {
                        rl_gui::bootstrap::reset_network_settings(&mut cfg);
                        cfg.save()
                            .map_err(|e| format!("reset network settings: {e}"))?;
                        // Loop: start again on the reset config.
                    }
                    // Unreachable: the network-kind window has no
                    // "Start with default settings" button. The arm is
                    // required for exhaustiveness; treat it as a plain
                    // retry (the config is untouched).
                    rl_gui::bootstrap::StartFailureAction::StartDefaults => {}
                }
                continue;
            }
        };

        let loop_result = slint::run_event_loop().map_err(|e| {
            // The close-requested handler may not have run (a platform
            // error ended the loop): `running.stop()` below stops the
            // driver instead of leaking its threads past process exit
            // without flushing the DB.
            eprintln!("raptor-lite: event loop ended with an error: {e}");
            format!("event loop: {e}")
        });
        // Normal close: the close handler already stopped the handle (its
        // `HideWindow` response ended the loop), so this is a bounded
        // no-op; an error close skips it, so this is the stop. Either way
        // the PLAN §4.5 5 s bound applies.
        running.stop();
        return loop_result;
    }
}

// ---------------------------------------------------------------------------
// --smoke (P6-W5c): headless self-test

/// The software-renderer platform (the ui_shots shape): one window, no
/// display. The `i-slint-backend-testing` backend is a dev-dependency and
/// can't be linked into a bin, so the production binary's headless mode
/// renders through Slint's software renderer.
struct SmokePlatform(std::rc::Rc<slint::platform::software_renderer::MinimalSoftwareWindow>);

impl slint::platform::Platform for SmokePlatform {
    fn create_window_adapter(
        &self,
    ) -> Result<std::rc::Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

/// The wallet the smoke create flow makes (the db lands at
/// `<data>/regtest/wallets/smoke-live.sqlite`).
const SMOKE_WALLET: &str = "smoke-live";
/// The vault password the smoke create flow types (a test fixture, never
/// printed — closed lane).
const SMOKE_PASSWORD: &str = "Sk9!vQ2#hTm4";
/// The quit-signal file the live test writes into the data dir (stable Rust
/// has no signal API and the allowlist is closed — no `signal` crate,
/// P4-A4-1 precedent).
const SMOKE_QUIT_FILE: &str = "smoke-quit";
/// How long each phase may take (generous: a cold harness node warms up
/// while the binary's Core scans).
const STEADY_LIMIT: Duration = Duration::from_secs(180);
const CREATE_LIMIT: Duration = Duration::from_secs(120);
const VERIFY_LIMIT: Duration = Duration::from_secs(60);
const SERVICES_LIMIT: Duration = Duration::from_secs(120);
const QUIT_LIMIT: Duration = Duration::from_secs(600);

/// `--smoke`: boot the app exactly like production and drive the create
/// flow to Home (the markers on stdout are the live test's assertions).
///
/// Regtest only (P6-W5c-F1): the flag ships in the release binary and the
/// create flow types the public `SMOKE_PASSWORD` constant, so it must never
/// run on a user's real network — it refuses after the config load and
/// before `bootstrap`, creating nothing.
fn run_smoke() -> Result<(), String> {
    let window = slint::platform::software_renderer::MinimalSoftwareWindow::new(
        slint::platform::software_renderer::RepaintBufferType::NewBuffer,
    );
    slint::platform::set_platform(Box::new(SmokePlatform(window)))
        .map_err(|e| format!("smoke: set the software platform: {e}"))?;

    // gui.toml from `$RL_DATA_DIR` (the live test sets it to a fresh dir and
    // pre-writes `network = "regtest"` + the harness's P2P ports).
    let cfg = GuiConfig::load_default().map_err(|e| format!("smoke: gui.toml: {e}"))?;
    // Refuse before `bootstrap` (P6-W5c-F1): a wallet named `smoke-live`
    // guarded by the public `SMOKE_PASSWORD` constant must never be created
    // in a user's real data dir. `main`'s error path prints the line on
    // stderr and exits non-zero.
    if cfg.network != Chain::Regtest {
        return Err(format!(
            "--smoke runs on regtest only (network is {})",
            cfg.network.name()
        ));
    }
    let running =
        rl_gui::bootstrap::bootstrap(&cfg).map_err(|e| format!("smoke: bootstrap: {e}"))?;
    println!("SMOKE boot-ok");

    // A failed run still stops through the close path (tick off, Core stop
    // within the 5 s bound, DB flushed) before the non-zero exit.
    match smoke_drive(&running, &cfg) {
        Ok(()) => {
            running.stop();
            println!("SMOKE exit-ok");
            Ok(())
        }
        Err(e) => {
            running.stop();
            Err(e)
        }
    }
}

/// One phase of the smoke state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SmokePhase {
    /// Wait for the Core's SPV side to be steady while the wallet is still
    /// empty (the dead-ledger scan gap — the live tests' `wait_steady_before_ui`).
    Steady,
    /// Welcome shown; fill the form and press Create.
    Create,
    /// Words shown once; "I wrote them down".
    Words,
    /// Verify the three picked positions.
    Verify,
    /// Outbound services: wait for the load, then Done/Continue.
    Services,
    /// Home reached; wait for the quit signal.
    WaitQuit,
}

/// Drive the create flow to Home on the running app (the manual pump: under
/// the software platform there is no event loop, so the repeating 200 ms
/// tick never fires on its own — `RunningApp::tick` is exactly the
/// documented hook for that case: it runs the timer body, draining the
/// pump's flushes into the VM and running one auto-lock tick). Returns when
/// the quit-signal file appears in the data dir.
fn smoke_drive(running: &rl_gui::bootstrap::RunningApp, cfg: &GuiConfig) -> Result<(), String> {
    use rl_core::api::SyncPhase;
    use rl_gui::vm::router::Screen;

    let app = running.app.clone();
    let vm = running.app_vm.clone();
    let latest = running.latest.clone();
    let quit_file = cfg.data_dir.join(SMOKE_QUIT_FILE);

    let mut phase = SmokePhase::Steady;
    let mut phase_since = Instant::now();
    let mut words: Vec<String> = Vec::new();
    let mut create_fired = false;
    let mut home_reported = false;

    loop {
        if phase == SmokePhase::WaitQuit && quit_file.is_file() {
            println!("SMOKE quit-signal-received");
            break;
        }

        let limit = match phase {
            SmokePhase::Steady => STEADY_LIMIT,
            SmokePhase::Create => CREATE_LIMIT,
            SmokePhase::Words | SmokePhase::Verify => VERIFY_LIMIT,
            SmokePhase::Services => SERVICES_LIMIT,
            SmokePhase::WaitQuit => QUIT_LIMIT,
        };
        if phase_since.elapsed() > limit {
            return Err(format!("smoke: stuck in {phase:?} past {limit:?}"));
        }

        // One 200 ms tick by hand (the app VM is NOT locked here — the tick
        // body takes it on this thread). The tick drained the pump's flushes
        // AND ran one auto-lock tick (which drains the pending `Core`
        // results — what routes Home once the services save lands), so both
        // reads below see fresh state.
        running.tick();

        // Read the steady-state predicate off the latest flush slot BEFORE
        // taking the app VM (the tick takes `latest` then the VM; keeping the
        // same order here avoids any lock-order surprise).
        let steady = latest
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|f: &UiFlush| f.sync.as_ref())
            .is_some_and(|s| s.phase == SyncPhase::SteadyState);

        let mut v = vm.lock().unwrap_or_else(|p| p.into_inner());
        // Real user input resets the idle clock; keep the wallet unlocked
        // for the whole run (auto-lock is 10 min by default, but the run
        // may idle inside a phase wait).
        v.note_activity();
        match phase {
            SmokePhase::Steady => {
                // A data dir that already holds a wallet opens on the lock
                // screen — the live test uses a fresh dir, so a Lock route
                // here is a setup error, not a flow step.
                if v.route() == Screen::Lock {
                    return Err("smoke: the data dir already holds a wallet (route Lock); \
                         the live test must use a fresh dir"
                        .into());
                }
                // The same predicate the live tests' `wait_steady_before_ui`
                // applies to the snapshot.
                if steady {
                    println!("SMOKE steady");
                    // The welcome screen's "Create" choice.
                    v.navigate(Screen::OnboardingCreate);
                    phase = SmokePhase::Create;
                    phase_since = Instant::now();
                }
            }
            SmokePhase::Create => {
                if !create_fired {
                    // What the user would type and press: the same globals
                    // the form fields two-way-bind, and the same callback
                    // the "Create wallet" button fires.
                    let o = app.global::<rl_gui::Onboarding>();
                    o.set_name(SMOKE_WALLET.into());
                    o.set_password(SMOKE_PASSWORD.into());
                    o.set_confirm_password(SMOKE_PASSWORD.into());
                    v.request_create();
                    create_fired = true;
                    println!("SMOKE create-requested");
                } else {
                    let oc = v.onboarding_create();
                    if oc.created() && oc.step() == rl_gui::vm::onboarding_create::Step::Words {
                        words = oc.words();
                        println!("SMOKE words-shown");
                        phase = SmokePhase::Words;
                        phase_since = Instant::now();
                    } else if !oc.create_in_flight() && !oc.error().is_empty() {
                        return Err(format!("smoke: create failed: {}", oc.error()));
                    }
                }
            }
            SmokePhase::Words => {
                v.onboarding_create_mut().i_wrote_them_down();
                println!("SMOKE wrote-down");
                phase = SmokePhase::Verify;
                phase_since = Instant::now();
            }
            SmokePhase::Verify => {
                let positions = v.onboarding_create().verify_positions();
                let answers: Vec<String> = positions.iter().map(|p| words[*p].clone()).collect();
                let done = v.onboarding_create_mut().submit_verify(&answers);
                if done {
                    // The wire callback does exactly this when the submit
                    // verifies.
                    v.finish_onboarding();
                    println!("SMOKE verified");
                    phase = SmokePhase::Services;
                    phase_since = Instant::now();
                }
            }
            SmokePhase::Services => match v.route() {
                Screen::OnboardingServices => {
                    // The "Done" button. Idempotent: a no-op until the
                    // autoloaded settings land (nothing to save yet — the
                    // pump retries the load, backing off), then exactly one
                    // `set_settings` flies (the in-flight guard), and the
                    // save landing routes Home through `pump_results`.
                    v.request_services_done();
                }
                // The save result routes Home (above); the route moved —
                // the "Done" press is done.
                Screen::Home => {
                    println!("SMOKE services-done");
                    phase = SmokePhase::WaitQuit;
                    phase_since = Instant::now();
                }
                _ => {}
            },
            // Home is stable: report it ONCE, then wait for the quit signal
            // (the `smoke-quit` file in the data dir — the loop's top breaks
            // when it appears and the process stops through the normal close
            // path). A route change away from Home while waiting shows in the
            // loop's stuck-limit error (the route must stay Home).
            SmokePhase::WaitQuit => {
                if v.route() == Screen::Home && !home_reported {
                    println!("SMOKE home-reached");
                    home_reported = true;
                }
            }
        }
        drop(v);
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}
