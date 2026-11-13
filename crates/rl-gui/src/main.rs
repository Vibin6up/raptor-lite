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
#![forbid(unsafe_code)]

use rl_gui::config::GuiConfig;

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

    // Everything the app is running on (Fable 030): one bootstrap shared
    // with the tests — driver startup + pump, Core handle, App + theme,
    // app VM, send/asset/preview wiring, event pump + initial snapshot,
    // the 200 ms tick and the close handler. Same order, initial route and
    // messages as before.
    let running = rl_gui::bootstrap::bootstrap(&cfg)?;

    let loop_result = slint::run_event_loop().map_err(|e| {
        // The close-requested handler may not have run (a platform error
        // ended the loop): `running.stop()` below stops the driver instead
        // of leaking its threads past process exit without flushing the DB.
        eprintln!("raptor-lite: event loop ended with an error: {e}");
        format!("event loop: {e}")
    });
    // Normal close: the close handler already stopped the handle (its
    // `HideWindow` response ended the loop), so this is a bounded no-op;
    // an error close skips it, so this is the stop. Either way the PLAN
    // §4.5 5 s bound applies.
    running.stop();
    loop_result
}
