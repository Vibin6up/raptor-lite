//! raptor-lite GUI binary entry point (PLAN §4.5/§7.4, P5-A1-1).
//!
//! The Slint event loop owns the main thread; nothing on it awaits or blocks
//! on `Core`. The live side runs on `LiveDriver`'s plain threads
//! (`spv_*` never inside tokio, PLAN §4.5); every `Core` call goes through
//! [`CoreHandle`] on its small multi-threaded tokio runtime; events flow to
//! the UI thread through [`events::spawn_pump`] at ≤ 10 flushes/s (each
//! flush is posted to the Slint thread, where the app VM — P5-A1-2 — feeds
//! its warnings to the toast queue and keeps them in the `latest` slot).
//!
//! Closing the window stops the driver (it joins) and shuts `Core` down
//! within 5 s, else the process exits with a warning (PLAN §4.5).
#![forbid(unsafe_code)]

use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rl_core::driver::LiveDriver;
use slint::{CloseRequestResponse, ComponentHandle, run_event_loop};

use rl_gui::App;
use rl_gui::config::{GuiConfig, Theme};
use rl_gui::core_handle::CoreHandle;
use rl_gui::events::{self, UiFlush};
use rl_gui::vm::{self, AppVm};

/// The close-path bound (PLAN §4.5: within 5 s, else exit with a warning).
const SHUTDOWN_BOUND: Duration = Duration::from_secs(5);

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("raptor-lite: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    // gui.toml (PLAN §4.6 `<data>/gui.toml`): a missing file or key means
    // the default; a malformed file fails loudly.
    let cfg = GuiConfig::load_default().map_err(|e| e.to_string())?;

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
    let (core, driver) = LiveDriver::start(base_core_cfg.clone(), connect)
        .map_err(|e| format!("start failed: {e}"))?;
    driver.spawn_startup();
    driver.spawn_pump(Duration::from_secs(5));

    let handle = CoreHandle::new(core, driver).map_err(|e| format!("core handle: {e}"))?;

    let app = Rc::new(App::new().map_err(|e| format!("slint: {e}"))?);
    app.global::<rl_gui::Theme>()
        .set_dark(cfg.theme == Theme::Dark);

    // The app VM (P5-A1-2): the router stack, the toast queue and the
    // lock/auto-lock state. Starts on onboarding (a fresh data dir has no
    // wallet); a locked-wallet start lands on the lock screen once the home
    // card reads the first snapshot. `auto_lock_minutes` is the idle limit
    // (PLAN §6.2, default 10).
    let app_vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        Some(handle.clone()),
        Duration::from_secs(u64::from(cfg.auto_lock_minutes) * 60),
        vm::router::Screen::OnboardingCreate,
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
    }
    vm::wire(&app, &app_vm);

    // The send flow (P5-A3-F2 — P5-A3-R N1): the form and the review sheet
    // wired with the real Core door (`CoreDoor`), so a valid form enables
    // Next and a Next press reaches Core (the live test drives the same
    // calls with its teed door). The VMs are bound into the callbacks; this
    // binding keeps them alive for the run too.
    let send_door: Arc<dyn vm::send::ReviewDoor> =
        Arc::new(vm::send::CoreDoor::new(handle.clone()));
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
    let _send_vms = (send_vm, review);

    // The IPFS preview (P5-A4-2, Fable 042): the asset detail's preview
    // fetches through the same Core door — the settings gate, the consent
    // read-modify-write and the decode all run on the Core runtime thread
    // (never the Slint thread, pattern 18). A row open issues the fetch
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
    // channel; the drain timer (below) applies it to the VM there.
    let (ui_flush_tx, ui_flush_rx) = std::sync::mpsc::channel::<UiFlush>();

    let pump_handle = handle.clone();
    let pump_lag_tx = ui_flush_tx.clone(); // lag recovery posts through the same channel
    let pump_initial_tx = ui_flush_tx.clone(); // the initial snapshot (below) posts through it
    let pump_ui_flush = ui_flush_tx;
    let pump = events::spawn_pump(
        handle.subscribe(),
        move || {
            // `Lagged`: the receiver missed events — re-read `snapshot()`
            // through the handle (PLAN §4.5) and post the re-read state.
            let h = pump_handle.clone();
            let tx = pump_lag_tx.clone();
            h.snapshot(move |res| match res {
                Ok(snap) => {
                    let flush = events::snapshot_to_flush(snap);
                    let _ = tx.send(flush);
                }
                Err(e) => tracing::error!("event pump: lag recovery snapshot failed: {e}"),
            });
        },
        move |flush: UiFlush| {
            if pump_ui_flush.send(flush).is_err() {
                tracing::error!("event pump: the UI flush receiver is gone");
            }
        },
    );
    if let Err(e) = pump {
        tracing::error!("raptor-lite: {e}");
        eprintln!("raptor-lite: {e}");
    }

    // P5-A2-E: the pump subscribed AFTER the Core's startup had (partly)
    // run — state booked before its first round (a startup-scan coin, a
    // restored wallet's balance) never arrives as an event (the bus does
    // not replay) and lag recovery fires only on `Lagged`. Post one
    // initial snapshot through the same channel so the first UI tick
    // starts from the current state, not from zero.
    let init_handle = handle.clone();
    let init_tx = pump_initial_tx;
    init_handle.snapshot(move |res| match res {
        Ok(snap) => {
            let _ = init_tx.send(events::snapshot_to_flush(snap));
        }
        Err(e) => tracing::error!("event pump: initial snapshot failed: {e}"),
    });

    // The 200 ms UI-thread tick (the kit's `Theme.m-normal`): drain the
    // pump's flushes into the VM (each `Warning` becomes a toast) and run
    // one auto-lock tick (drain Core results + idle check).
    {
        let vm_tick = app_vm.clone();
        let slot_tick = latest.clone();
        let rx_tick = ui_flush_rx;
        let tick = slint::Timer::default();
        tick.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(200),
            move || {
                while let Ok(flush) = rx_tick.try_recv() {
                    *slot_tick.lock().unwrap_or_else(|p| p.into_inner()) = Some(flush.clone());
                    let mut v = vm_tick.lock().unwrap_or_else(|p| p.into_inner());
                    v.handle_flush(&flush);
                }
                let mut v = vm_tick.lock().unwrap_or_else(|p| p.into_inner());
                v.on_auto_lock_tick();
            },
        );
    }

    // Note: a network switch (`CoreHandle::restart`) re-creates the `Core` —
    // the pump then sits on the old bus; the screen layer respawns it with
    // `handle.subscribe()` when it lands (P5-A1-2 onward).
    // The close handler is `FnMut`, so the handle it stops is boxed in a
    // slot it can take out (it fires at most once in practice).
    let close_handle: Arc<Mutex<Option<CoreHandle>>> = Arc::new(Mutex::new(Some(handle.clone())));
    app.window().on_close_requested(move || {
        if let Some(h) = close_handle
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            stop_with_watchdog(h);
        }
        CloseRequestResponse::HideWindow
    });

    if let Err(e) = app.show() {
        return Err(format!("failed to show the window: {e}"));
    }
    match run_event_loop() {
        Ok(()) => Ok(()),
        Err(e) => {
            // The close-requested handler may not have run (a platform
            // error ended the loop): stop the driver here instead of
            // leaking its threads past process exit without flushing the DB.
            eprintln!("raptor-lite: event loop ended with an error: {e}");
            stop_with_watchdog(handle);
            Err(format!("event loop: {e}"))
        }
    }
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
