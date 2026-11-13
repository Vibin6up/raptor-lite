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
    let mut cfg = GuiConfig::load_default().map_err(|e| e.to_string())?;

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
                match action {
                    rl_gui::bootstrap::StartFailureAction::Quit => return Ok(()),
                    rl_gui::bootstrap::StartFailureAction::Reset => {
                        rl_gui::bootstrap::reset_network_settings(&mut cfg);
                        cfg.save()
                            .map_err(|e| format!("reset network settings: {e}"))?;
                        // Loop: start again on the reset config.
                    }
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
