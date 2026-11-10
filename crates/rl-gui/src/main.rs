//! raptor-lite GUI binary entry point (PLAN §4.5/§7.4, P5-A1-1).
//!
//! The Slint event loop owns the main thread; nothing on it awaits or blocks
//! on `Core`. The live side runs on `LiveDriver`'s plain threads
//! (`spv_*` never inside tokio, PLAN §4.5); every `Core` call goes through
//! [`CoreHandle`] on its small multi-threaded tokio runtime; events flow to
//! the UI thread through [`events::spawn_pump`] at ≤ 10 flushes/s (each
//! flush is posted to the Slint thread and kept in the `latest` slot the
//! view-model layer — P5-A1-2 onward — consumes).
//!
//! Closing the window stops the driver (it joins) and shuts `Core` down
//! within 5 s, else the process exits with a warning (PLAN §4.5).
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rl_core::driver::LiveDriver;
use slint::{CloseRequestResponse, ComponentHandle, run_event_loop};

use rl_gui::App;
use rl_gui::config::{GuiConfig, Theme};
use rl_gui::core_handle::CoreHandle;
use rl_gui::events::{self, UiFlush};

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
    let (core, driver) =
        LiveDriver::start(cfg.to_core_config(), None).map_err(|e| format!("start failed: {e}"))?;
    driver.spawn_startup();
    driver.spawn_pump(Duration::from_secs(5));

    let handle = CoreHandle::new(core, driver).map_err(|e| format!("core handle: {e}"))?;

    let app = App::new().map_err(|e| format!("slint: {e}"))?;
    app.global::<rl_gui::Theme>()
        .set_dark(cfg.theme == Theme::Dark);

    // The latest flush the pump posts ON the Slint thread; the view-model
    // layer (P5-A1-2 onward) reads it. Kept here so the handoff point is
    // visible at the top level.
    let latest: Arc<Mutex<Option<UiFlush>>> = Arc::new(Mutex::new(None));

    let pump_handle = handle.clone();
    let pump_latest_lag = latest.clone();
    let pump_latest_deliver = latest.clone();
    let pump = events::spawn_pump(
        handle.subscribe(),
        move || {
            // `Lagged`: the receiver missed events — re-read `snapshot()`
            // through the handle (PLAN §4.5) and post the re-read state.
            let h = pump_handle.clone();
            let slot = pump_latest_lag.clone();
            h.snapshot(move |res| match res {
                Ok(snap) => {
                    let flush = events::snapshot_to_flush(snap);
                    let _ = slint::invoke_from_event_loop(move || {
                        *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(flush);
                    });
                }
                Err(e) => tracing::error!("event pump: lag recovery snapshot failed: {e}"),
            });
        },
        move |flush: UiFlush| {
            let slot = pump_latest_deliver.clone();
            let _ = slint::invoke_from_event_loop(move || {
                *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(flush);
            });
        },
    );
    if let Err(e) = pump {
        tracing::error!("raptor-lite: {e}");
        eprintln!("raptor-lite: {e}");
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
