//! One bootstrap for the GUI binary and the tests (Fable 030).
//!
//! Before Fable 030 no test ran what `main.rs` builds: every UI test made its
//! own `AppVm::new(.., route)` and fed it by hand, so a screen could pass
//! every test and still have no way in — or no data — in the real app
//! (findings 001, 002, 003, 009, 012). This module moves everything
//! `main.rs::run()` did after `GuiConfig::load_default()` into one library
//! function: [`bootstrap`] starts `LiveDriver` (startup + pump), builds the
//! `CoreHandle`, the `App` and the theme, the app VM, the send and asset
//! flows, the preview door, the event pump + initial snapshot, the 200 ms
//! tick and the close handler, and returns a `RunningApp` that owns what
//! must stay alive.
//!
//! `main` shrinks to: load config → [`bootstrap`] → `run_event_loop` → stop.
//! Tests pass a `GuiConfig` whose `data_dir` is a temp dir and whose
//! `connect` entry is dead (nothing dials it) and boot the real wiring
//! node-less; the Slint backend must be initialised before the call (the
//! `i_slint_backend_testing` helpers the UI tests use).

use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rl_core::driver::LiveDriver;
use slint::ComponentHandle;

use crate::App;
use crate::config::{ConfigError, GuiConfig, Theme};
use crate::core_handle::CoreHandle;
use crate::events::{self, UiFlush};
use crate::vm::{self, AppVm};

/// The close-path bound (PLAN §4.5: within 5 s, else exit with a warning).
const SHUTDOWN_BOUND: Duration = Duration::from_secs(5);

/// Everything the app is running on, owned for as long as the window lives:
/// the `App`, the app VM, the Core handle, the latest-flush slot, the pump
/// channel, the 200 ms tick and the VM bindings the callbacks hold (dropping
/// them would end the callbacks' lives before the window's).
pub struct RunningApp {
    /// The Slint window (already shown).
    pub app: Rc<App>,
    /// The app VM (router stack, toast queue, lock/auto-lock state).
    pub app_vm: Rc<Mutex<AppVm>>,
    /// The only door into `Core` (clone it before [`Self::stop`] to probe the
    /// driver afterwards).
    pub handle: CoreHandle,
    /// The latest flush, read by screen cards; updated on the UI thread by
    /// the 200 ms drain timer or [`Self::tick`] (the handoff point).
    pub latest: Arc<Mutex<Option<UiFlush>>>,
    /// The pump's receiver side, shared between the repeating timer and
    /// [`Self::tick`] (one drain at a time).
    flush_rx: Arc<Mutex<std::sync::mpsc::Receiver<UiFlush>>>,
    /// The repeating 200 ms tick (the kit's `Theme.m-normal`).
    tick: slint::Timer,
    /// The send form + review VMs bound into the callbacks (keep-alive; the
    /// asset flows hold clones through the app VM as well). Never read:
    /// owning them keeps the callback bindings alive for the run.
    #[allow(dead_code)]
    send_vms: (Arc<Mutex<vm::send::SendVm>>, Arc<Mutex<vm::send::ReviewVm>>),
}

impl RunningApp {
    /// One 200 ms tick by hand (test hook, Fable 030): runs exactly the body
    /// of the repeating timer — drain the pump's flushes into the VM (each
    /// `Warning` becomes a toast; the latest lands in the `latest` slot) and
    /// run one auto-lock tick (drain Core results + idle check). Tests drive
    /// it instead of waiting on the clock (under backends without an event
    /// loop the repeating timer never fires at all).
    pub fn tick(&self) {
        let mut rx = self.flush_rx.lock().unwrap_or_else(|p| p.into_inner());
        tick_body(&self.latest, &self.app_vm, &mut rx);
    }

    /// Stop everything within the PLAN §4.5 bound: deactivate the tick, then
    /// stop the handle on a watchdog thread (it joins; past 5 s, warn and
    /// detach — the detached thread dies with the process). Consumes the app:
    /// the window is closed by this point (or about to be). A close the
    /// close-handler already handled stops nothing again (its slots are
    /// taken), so calling this after a normal window close is a no-op.
    pub fn stop(self) {
        self.tick.stop();
        let handle = self.handle;
        stop_with_watchdog(handle);
        // The rest of the app (window, VM, slot, timer, VM bindings) drops
        // with `self` at scope end — after the Core stop, in field order.
    }
}

/// What the user chose in the start-failure window (Fable 005 item 4;
/// Fable 052 adds the settings kind).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartFailureAction {
    /// "Reset network settings": `gui.toml` was written WITHOUT socks5 /
    /// Electrum — start again.
    Reset,
    /// "Start with default settings" (settings kind): the caller quarantines
    /// the damaged `gui.toml` (renamed with a timestamp, never deleted or
    /// overwritten) and loads the default.
    StartDefaults,
    /// "Quit": the process exits.
    Quit,
}

/// Strip the network options from `cfg` (Fable 005 item 4 — the
/// start-failure window's "Reset network settings" button): no proxy, no
/// Electrum. The direct connection the reset falls back to is an EXPLICIT
/// user action — the app never connects direct silently (fail-closed,
/// P4F-12).
pub fn reset_network_settings(cfg: &mut GuiConfig) {
    // P6-V15 (finding 022): both proxy keys — the switch off AND the
    // address cleared (`socks5 = ""`, `socks5_enabled = false`).
    cfg.socks5 = None;
    cfg.socks5_enabled = false;
    cfg.electrum_enabled = false;
    // Back to the curated list (a fresh file's value); Electrum is off.
    cfg.electrum_servers = crate::config::curated_electrum_servers();
}

/// The settings-kind window's message (Fable 052): the file exists but will
/// not load, so the user sees WHY (the [`ConfigError`]) and — when the
/// damaged file set a proxy — that the default settings connect without it.
/// Pure (no I/O, no Slint): the `run()` caller builds it before showing the
/// window.
pub fn settings_failure_text(err: &ConfigError, proxy: bool) -> String {
    let message = err.to_string();
    let mut text = crate::i18n::tr_args(
        "Raptor Lite could not read its settings file (gui.toml): {}.",
        &[&message],
    );
    if proxy {
        text.push_str(&crate::i18n::tr(
            " This file set a proxy (socks5). Default settings connect without it.",
        ));
    }
    text
}

/// Why the app could not start: what the start-failure window shows (Fable
/// 005 item 4; finding 012; Fable 052).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartFailure {
    /// Another Raptor Lite process holds this data folder's lock (finding
    /// 012): the start-failure window says so, with no "Reset network
    /// settings" (a reset cannot help), and the process exits.
    AlreadyRunning,
    /// The data folder could not be opened or written (P6-X126 — a
    /// `CoreError::Io` from the live start): the window shows the plain
    /// folder words, with no "Reset network settings" (a reset cannot
    /// help a folder the disk will not take) and no `gui.toml` path. The
    /// raw error goes to the log only.
    DataFolder,
    /// Any other start failure (a bad proxy or Electrum endpoint, a window
    /// that would not build): the message the start-failure window shows,
    /// with "Reset network settings" + "Quit".
    Failed(String),
    /// `gui.toml` failed to LOAD (a parse or type error, Fable 052): the
    /// settings kind — "Start with default settings" + "Quit". `message` is
    /// [`settings_failure_text`]; `proxy` — the damaged file (or its backup)
    /// mentioned `socks5`, which makes Quit the default action. [`bootstrap`]
    /// never returns it: `run()` builds it from the load error, before any
    /// bootstrap.
    Settings { message: String, proxy: bool },
}

impl std::fmt::Display for StartFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // The Core's own user-safe text (one wording for GUI and CLI).
            StartFailure::AlreadyRunning => {
                write!(f, "{}", rl_core::api::CoreError::AlreadyRunning)
            }
            // P6-X126: the plain folder words (the raw I/O error is
            // logged, never shown).
            StartFailure::DataFolder => {
                write!(
                    f,
                    "{}",
                    crate::i18n::tr("The data folder can't be opened or written. Check the free disk space and the folder's permissions, then start Raptor Lite again.").into_owned()
                )
            }
            StartFailure::Failed(msg) => f.write_str(msg),
            StartFailure::Settings { message, .. } => f.write_str(message),
        }
    }
}

impl std::error::Error for StartFailure {}

impl From<String> for StartFailure {
    fn from(msg: String) -> Self {
        StartFailure::Failed(msg)
    }
}

/// Build the start-failure window for `failure` (Fable 005 item 4; finding
/// 012; Fable 052), not yet shown: the message, the `gui.toml` path and the
/// buttons a failure of that kind offers, with the callbacks wired — "Reset
/// network settings" records [`StartFailureAction::Reset`], "Start with
/// default settings" [`StartFailureAction::StartDefaults`], and "Quit"
/// leaves the choice at [`StartFailureAction::Quit`]; all three end the
/// event loop. For [`StartFailure::AlreadyRunning`] and
/// [`StartFailure::DataFolder`] the window has no first button and no path:
/// only the plain message and "Quit". For [`StartFailure::Settings`] with a
/// proxy, Quit is the default action (Fable 052: one Enter must never start
/// direct). [`open_start_failure`] shows it and points the initial focus.
pub fn start_failure_window(
    failure: &StartFailure,
    cfg: &GuiConfig,
) -> Result<(crate::StartError, Arc<Mutex<StartFailureAction>>), String> {
    let win = crate::StartError::new().map_err(|e| format!("slint: {e}"))?;
    // P6-X40 (review C2): the window wears the config's theme and colour scheme, so a failed
    // first start looks like the app would (Light + Blue); the settings kind gets
    // `GuiConfig::defaults` from main.rs, i.e. a new install's look.
    win.global::<crate::Theme>()
        .set_dark(cfg.theme == Theme::Dark);
    win.global::<crate::Theme>().set_scheme(cfg.scheme.index());
    win.set_message(failure.to_string().into());
    let gui_toml = || -> slint::SharedString {
        cfg.data_dir
            .join("gui.toml")
            .to_string_lossy()
            .into_owned()
            .into()
    };
    match failure {
        // P6-X126: the data-folder kind wears the same shape as "already
        // running" — a reset cannot help a folder the disk will not take.
        StartFailure::AlreadyRunning | StartFailure::DataFolder => {
            win.set_can_reset(false);
            win.set_config_path("".into());
        }
        StartFailure::Failed(_) => {
            win.set_can_reset(true);
            win.set_config_path(gui_toml());
        }
        StartFailure::Settings { proxy, .. } => {
            win.set_can_reset(true);
            win.set_config_path(gui_toml());
            win.set_settings_error(true);
            win.set_quit_is_default(*proxy);
        }
    }
    let choice = Arc::new(Mutex::new(StartFailureAction::Quit));
    {
        let c = Arc::clone(&choice);
        win.on_reset(move || {
            *c.lock().unwrap_or_else(|p| p.into_inner()) = StartFailureAction::Reset;
            let _ = slint::quit_event_loop();
        });
    }
    {
        let c = Arc::clone(&choice);
        win.on_start_defaults(move || {
            *c.lock().unwrap_or_else(|p| p.into_inner()) = StartFailureAction::StartDefaults;
            let _ = slint::quit_event_loop();
        });
    }
    win.on_quit(|| {
        let _ = slint::quit_event_loop();
    });
    Ok((win, choice))
}

/// The start-failure kind for a `LiveDriver::start` error (finding 012;
/// P6-X126): another copy holds the folder lock (`AlreadyRunning`), the
/// folder could not be opened or written (`DataFolder` — a
/// `CoreError::Io`), anything else the network kind (`Failed`).
fn start_failure_for(e: &rl_core::api::CoreError) -> StartFailure {
    match e {
        rl_core::api::CoreError::AlreadyRunning => StartFailure::AlreadyRunning,
        rl_core::api::CoreError::Io(_) => StartFailure::DataFolder,
        e => StartFailure::Failed(format!("start failed: {e}")),
    }
}

/// [`start_failure_window`], shown, with its initial focus — everything but
/// the event loop (P6-G16-F1): [`show_start_failure`] runs the loop on it,
/// and the headless tests call this same function, so they check the window
/// the real path shows. The focus goes after `show()`, once the properties
/// are set: Quit when quit-is-default, else the settings kind's first
/// button; the network and "already running" kinds get NO default focus
/// (main's behaviour: one Enter must not strip the proxy, P4F-12).
pub fn open_start_failure(
    failure: &StartFailure,
    cfg: &GuiConfig,
) -> Result<(crate::StartError, Arc<Mutex<StartFailureAction>>), String> {
    let (win, choice) = start_failure_window(failure, cfg)?;
    win.show().map_err(|e| format!("slint: {e}"))?;
    win.invoke_focus_default_button();
    Ok((win, choice))
}

/// Show the start-failure window (Fable 005 item 4; Fable 052 adds the
/// settings kind) and run the event loop until the user picks a button. A
/// start failure must not exit the app with no window: for a bad proxy or
/// Electrum endpoint the window shows the error and the `gui.toml` path,
/// and offers "Reset network settings" (the caller writes `gui.toml`
/// without socks5/electrum and starts again) and "Quit"; for a damaged
/// gui.toml, "Start with default settings" (the caller quarantines the
/// damaged file and loads the default) and "Quit"; for another copy
/// already running on this folder (finding 012) it says so and offers only
/// "Quit". Never connect direct silently: the reset is an explicit user
/// action (fail-closed, P4F-12). "Quit" or a window close ends the loop
/// with the default `Quit` choice.
pub fn show_start_failure(
    failure: &StartFailure,
    cfg: &GuiConfig,
) -> Result<StartFailureAction, String> {
    // `_win` keeps the window alive until the loop ends.
    let (_win, choice) = open_start_failure(failure, cfg)?;
    slint::run_event_loop().map_err(|e| format!("event loop: {e}"))?;
    Ok(*choice.lock().unwrap_or_else(|p| p.into_inner()))
}

/// The one bootstrap (Fable 030): everything `main.rs::run()` used to do by
/// hand after `GuiConfig::load_default()`, behind one function the tests
/// share. See the module docs for the split.
///
/// `cfg` carries the resolved data dir (`cfg.data_dir`) and every gui.toml
/// value; the tests build it from a temp dir with a dead `connect` entry.
/// The Slint backend must already be initialised (real platform in `main`;
/// `i_slint_backend_testing` in the tests).
pub fn bootstrap(cfg: &GuiConfig) -> Result<RunningApp, StartFailure> {
    bootstrap_with_send_door(cfg, None)
}

/// [`bootstrap`] with the send door injected (P6-W8 — the P5-FX-JRN-R note):
/// the production wiring builds a `vm::send::CoreDoor` from the process Core
/// handle; the tests pass a recording fake so the bootstrapped form's Next
/// reaches a door they observe. Slint callbacks are single-handler — a
/// second `vm::wire_send` would REPLACE the bootstrapped handler, not tee
/// it — so the door must exist at construction time.
pub fn bootstrap_with_send_door(
    cfg: &GuiConfig,
    send_door: Option<Arc<dyn vm::send::ReviewDoor>>,
) -> Result<RunningApp, StartFailure> {
    // P6-L0: the interface language applies at once, before the first frame:
    // `slint::select_bundled_translation` re-renders every `@tr` text in the
    // chosen language; English costs nothing (no table, no allocation).
    crate::i18n::select(cfg.language.as_str());
    // Start the live side (frozen `LiveDriver::start`) OUTSIDE any tokio
    // runtime, exactly as the CLI always did (PLAN §4.5).
    // The startup config doubles as the base for the restore screen's
    // Fast-mode restart (P5-A2-2 decision 2): Electrum on + the gui.toml
    // servers, same values the Core started with.
    let base_core_cfg = cfg.to_core_config();
    // The optional `connect` list (P5-A2-E): empty means the normal seeds +
    // address book (mainnet default); set it to reach a specific node (the
    // regtest harness ports, which regtest has no built-in seeds for).
    let connect = cfg.connect_list();
    // Finding 012: `Core::start` takes the data folder's lock; another
    // copy holding it is its own failure kind (the window offers no reset).
    let (core, driver) = LiveDriver::start(base_core_cfg.clone(), connect).map_err(|e| {
        // P6-X126: the raw error goes to the log only; the window shows
        // the plain words for the kind (no raw I/O text on screen).
        tracing::error!("live start failed: {e}");
        start_failure_for(&e)
    })?;
    // P5-FX-001 (Fable 001): pick the first route BEFORE the `Core` moves
    // into the handle — a read of the runtime slot with no disk or network
    // I/O beyond what `LiveDriver::start` already did. A data dir holding a
    // wallet opens on the lock screen (its only stack entry); a fresh dir
    // on the WELCOME screen (P5-FX-002a item 1 — the Create / Restore /
    // Import choice; before it went straight into onboarding create).
    let wallet_status = core.wallet_status();
    driver.spawn_startup();
    driver.spawn_pump(Duration::from_secs(5));

    let handle = CoreHandle::new(core, driver).map_err(|e| format!("core handle: {e}"))?;
    // P5-FX-005 (Fable 005 item 1): the fallback config a FAILED restart
    // (after the teardown) restarts on — what this Core was started with.
    handle.note_config(base_core_cfg.clone());

    let app = Rc::new(App::new().map_err(|e| format!("slint: {e}"))?);
    // P6-L0: the boot-time `i18n::select` ran before any component instance
    // existed, so its Slint half was a no-op; the table registered itself
    // just now with this first instance — re-apply the choice so the first
    // frame is already in the saved language.
    crate::i18n::sync_with_slint();
    app.global::<crate::Theme>()
        .set_dark(cfg.theme == Theme::Dark);
    app.global::<crate::Theme>().set_scheme(cfg.scheme.index());
    // P6-M16: Windows draws its own title bar (frameless window; move/resize through
    // the winit accessor, close through the close handler below); Linux keeps its
    // native bar.
    crate::window::setup(
        &app,
        crate::window::OWN_TITLE_BAR,
        Rc::new(crate::window::WinitMover),
    );

    // The app VM (P5-A1-2): the router stack, the toast queue and the
    // lock/auto-lock state. The first route comes from the wallet's state
    // (P5-FX-001, Fable 001): a wallet exists → the lock screen, as the
    // only stack entry; a fresh dir → the welcome screen (P5-FX-002a item
    // 1), whose three choices open create / restore / import.
    // `auto_lock_minutes` is the idle limit (PLAN §6.2, default 10).
    let first_route = if wallet_status.exists {
        vm::router::Screen::Lock
    } else {
        vm::router::Screen::OnboardingWelcome
    };
    let app_vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        Some(handle.clone()),
        Duration::from_secs(u64::from(cfg.auto_lock_minutes) * 60),
        first_route,
    )));
    {
        let mut v = app_vm.lock().unwrap_or_else(|p| p.into_inner());
        v.start();
        v.set_base_config(base_core_cfg);
        // gui.toml (P5-B1-3 decision 2): the wallet's chain (address display
        // + the explorer base URL) and whether history rows open explorer
        // links (default off).
        v.set_gui_settings(cfg.network, cfg.explorer_links);
        // The loaded gui.toml itself (P5-B3-1): the settings screens seed
        // their fields from it and write it back on save.
        v.apply_gui_config(cfg.clone());
        // P6-V48: the system's Save/Open dialogs (the wallet backup and
        // its restore). The VM's default opens none (the tests' safety).
        v.set_file_dialog(Box::new(vm::file_dialog::RfdDialog));
    }
    vm::wire(&app, &app_vm);

    // The send flow (P5-A3-F2 — P5-A3-R N1): the form and the review sheet
    // wired with the real Core door (`CoreDoor`), so a valid form enables
    // Next and a Next press reaches Core (the live test drives the same
    // calls with its teed door). The VMs are bound into the callbacks; the
    // `RunningApp` keeps them alive for the run.
    // P6-W8 seam: an injected door (a recording fake in the tests) stands
    // in for the Core door; production passes `None`.
    let send_door: Arc<dyn vm::send::ReviewDoor> = match send_door {
        Some(door) => door,
        None => Arc::new(vm::send::CoreDoor::new(handle.clone())),
    };
    let (send_vm, review) = vm::wire_send(&app, cfg.network, send_door.clone(), Some(&app_vm));
    // The ASSET send (P5-A4-1b, decision 2): the asset detail's form fires
    // `Core::draft_asset_send` through the SAME door and opens the SAME
    // review sheet + confirm path as the send flow above (Claude 11-11:
    // wired through the same place; the test checks an app built through
    // this wiring reaches the review sheet for an asset send). The result
    // lands on the VM's result channel, so the app VM binds the shared
    // review VM first.
    {
        let mut v = app_vm.lock().unwrap_or_else(|p| p.into_inner());
        v.set_asset_review(review.clone());
    }
    vm::assets::wire_asset_send(&app, &app_vm, &review, &send_door);

    // The IPFS preview (P5-A4-2, Fable 042): the asset detail's preview
    // fetches through the same Core door — the settings gate, the consent
    // read-modify-write and the decode all run on the Core runtime thread
    // (never the UI thread, pattern 18). A row open issues the fetch
    // once the app VM binds the door; the result lands through the same
    // result channel as every other `Core` call.
    let preview_door: Arc<dyn vm::assets::PreviewDoor> =
        Arc::new(vm::assets::AssetCoreDoor::new(handle.clone()));
    {
        let mut v = app_vm.lock().unwrap_or_else(|p| p.into_inner());
        v.set_preview_door(preview_door.clone());
    }
    vm::assets::wire_asset_preview(&app, &app_vm, &preview_door);

    // The latest flush, read by screen cards; updated on the UI thread by
    // the 200 ms drain timer below (the handoff point stays visible here).
    let latest: Arc<Mutex<Option<UiFlush>>> = Arc::new(Mutex::new(None));

    // The pump's deliver closure runs on the pump thread and must be
    // `Send` — it therefore hands each `UiFlush` to the UI thread through a
    // channel; the drain timer (below) applies it to the VM there. The
    // receiver sits behind a mutex so the repeating timer and
    // `RunningApp::tick` share one drain.
    let (ui_flush_tx, ui_flush_rx) = std::sync::mpsc::channel::<UiFlush>();
    let flush_rx = Arc::new(Mutex::new(ui_flush_rx));

    // Fable 003: the event pump is a function of the handle. The wiring
    // subscribes the pump to the `Core`'s bus, spawns the pump thread, and
    // posts one snapshot flush through the same channel (P5-A2-E: the pump
    // subscribes AFTER the Core's startup had (partly) run — state booked
    // before its first round, a startup-scan coin, a restored wallet's
    // balance, never arrives as an event because the bus does not replay,
    // and lag recovery fires only on `Lagged`; the snapshot is the
    // guaranteed first paint). The pump's deliver closure runs on the pump
    // thread and must be `Send` — it therefore hands each `UiFlush` to the
    // UI thread through a channel; the drain timer (below) applies it to
    // the VM there. The receiver sits behind a mutex so the repeating
    // timer and `RunningApp::tick` share one drain.
    //
    // `CoreHandle::attach_pump` runs the wiring NOW (the initial pump +
    // snapshot) and re-runs it after EVERY successful `restart` (Fast
    // restore; Settings → Network → Save) against the NEW `Core` — before
    // Fable 003 the pump sat on the dropped bus and the UI froze
    // (balance, sync pill, rows, toasts and "Reconnecting…") after either
    // action. No caller can forget to re-subscribe.
    let lag_tx = ui_flush_tx.clone();
    let deliver_tx = ui_flush_tx.clone();
    let snap_tx = ui_flush_tx;
    handle.attach_pump(move |h: &CoreHandle| {
        // Per-call clones: the wiring may run again after every restart —
        // the old pump exits with its bus, the new pump takes fresh
        // senders (the `Fn` closure may not move its captures out).
        let lag_h = h.clone();
        let lag = lag_tx.clone();
        let pump_deliver = deliver_tx.clone();
        let snap_flush = snap_tx.clone();
        let pump = events::spawn_pump(
            h.subscribe(),
            move || {
                // `Lagged`: the receiver missed events — re-read
                // `snapshot()` through the handle (PLAN §4.5) and post the
                // re-read state.
                let hh = lag_h.clone();
                let tx = lag.clone();
                hh.snapshot(move |res| match res {
                    Ok(snap) => {
                        let flush = events::snapshot_to_flush(snap);
                        let _ = tx.send(flush);
                    }
                    Err(e) => tracing::error!("event pump: lag recovery snapshot failed: {e}"),
                });
            },
            move |flush: UiFlush| {
                if pump_deliver.send(flush).is_err() {
                    tracing::error!("event pump: the UI flush receiver is gone");
                }
            },
        );
        if let Err(e) = pump {
            tracing::error!("raptor-lite: {e}");
            eprintln!("raptor-lite: {e}");
        }
        // One snapshot flush through the handle's door (the cached read is
        // instant; the call keeps the door the app always uses): the first
        // UI tick starts from the current state, not from zero.
        h.snapshot(move |res| match res {
            Ok(snap) => {
                if snap_flush.send(events::snapshot_to_flush(snap)).is_err() {
                    tracing::error!("event pump: the UI flush receiver is gone");
                }
            }
            Err(e) => tracing::error!("event pump: snapshot flush failed: {e}"),
        });
    });

    // The 200 ms UI-thread tick (the kit's `Theme.m-normal`): drain the
    // pump's flushes into the VM (each `Warning` becomes a toast) and run
    // one auto-lock tick (drain Core results + idle check). Under backends
    // without an event loop the `start` below is a silent no-op — the test
    // `RunningApp::tick` then drives the same body by hand.
    let tick = slint::Timer::default();
    {
        let vm_tick = app_vm.clone();
        let slot_tick = Arc::clone(&latest);
        let rx_tick = Arc::clone(&flush_rx);
        tick.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(200),
            move || {
                let mut rx = rx_tick.lock().unwrap_or_else(|p| p.into_inner());
                tick_body(&slot_tick, &vm_tick, &mut rx);
            },
        );
    }

    // The close handler is `FnMut`, so the handle it stops is boxed in a
    // slot it can take out (it fires at most once in practice). P6-V26
    // (consolidation spec §3.3): while a consolidation round is still
    // queued the Tools guard keeps the window and asks first; Core stops
    // only when the window really closes.
    let close_handle: Arc<Mutex<Option<CoreHandle>>> = Arc::new(Mutex::new(Some(handle.clone())));
    vm::tools::install_close_guard(&app, &app_vm, move || {
        if let Some(h) = close_handle
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            stop_with_watchdog(h);
        }
    });

    if let Err(e) = app.show() {
        let message = e.to_string();
        return Err(crate::i18n::tr_args("failed to show the window: {}", &[&message]).into());
    }

    Ok(RunningApp {
        app,
        app_vm,
        handle,
        latest,
        flush_rx,
        tick,
        send_vms: (send_vm, review),
    })
}

/// The tick body (shared by the repeating timer and [`RunningApp::tick`]):
/// drain the pump's flushes into the VM (each `Warning` becomes a toast; the
/// latest lands in the slot screen cards read), then run one auto-lock tick
/// (drain Core results + idle check).
fn tick_body(
    latest: &Arc<Mutex<Option<UiFlush>>>,
    app_vm: &Rc<Mutex<AppVm>>,
    rx: &mut std::sync::mpsc::Receiver<UiFlush>,
) {
    while let Ok(flush) = rx.try_recv() {
        *latest.lock().unwrap_or_else(|p| p.into_inner()) = Some(flush.clone());
        let mut v = app_vm.lock().unwrap_or_else(|p| p.into_inner());
        v.handle_flush(&flush);
    }
    let mut v = app_vm.lock().unwrap_or_else(|p| p.into_inner());
    v.on_auto_lock_tick();
}

/// Stop the handle on a watchdog thread: the close handler runs ON the UI
/// thread, and PLAN §4.5 bounds the whole close to 5 s — past it, warn and
/// let the process exit (the detached thread dies with it).
fn stop_with_watchdog(handle: CoreHandle) {
    let done = Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    let worker = std::thread::Builder::new()
        .name("core-stop".into())
        .spawn(move || {
            handle.stop();
            flag.store(true, Ordering::SeqCst);
        });
    let Ok(worker) = worker else {
        eprintln!("raptor-lite: cannot spawn the shutdown thread; exiting without a clean stop");
        return;
    };
    let started = Instant::now();
    while !done.load(Ordering::SeqCst) {
        if started.elapsed() >= SHUTDOWN_BOUND {
            tracing::warn!(
                "raptor-lite: shutdown exceeded {SHUTDOWN_BOUND:?}; exiting with a warning"
            );
            eprintln!("raptor-lite: shutdown exceeded 5 s; exiting with a warning");
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if done.load(Ordering::SeqCst) {
        let _ = worker.join();
    }
    // Past the bound: leave the thread running; the process exits within
    // milliseconds (after the event loop returns) and the driver has
    // already warned on its own 5 s join bounds.
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_core::api::CoreError;

    /// P6-X126: a `CoreError::Io` from the live start (the data folder
    /// can't be opened or written) is the `DataFolder` kind, whose plain
    /// text names the folder — never the raw error; every other failure
    /// keeps its old shape ("already running", "start failed: …").
    #[test]
    fn io_start_error_is_the_data_folder_kind() {
        let io = CoreError::Io("wallet.sqlite: no space left on device".to_owned());
        assert_eq!(start_failure_for(&io), StartFailure::DataFolder);
        assert_eq!(
            StartFailure::DataFolder.to_string(),
            "The data folder can't be opened or written. Check the free disk space and the folder's permissions, then start Raptor Lite again."
        );
        assert_eq!(
            start_failure_for(&CoreError::AlreadyRunning),
            StartFailure::AlreadyRunning
        );
        let other = CoreError::Other("boom".to_owned());
        assert_eq!(
            start_failure_for(&other),
            StartFailure::Failed("start failed: boom".to_owned())
        );
    }
}
