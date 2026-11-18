//! Receive screen (`receive` in the P5-T2 registry) — through the bootstrap (P6-W6a,
//! Fable 030).
//!
//! `ShotCtx::stage_home`, back to Home (rail), then the home screen's Receive button
//! (`Core::receive_address` is LOCAL — it works offline): the product generates a real
//! receive address for the scripted wallet (mainnet), so the shot shows a real address,
//! its QR and the copy hint — the richest state the scripted world can show. The
//! amount/label request fields stay empty (nothing was requested).
//!
//! Visible difference vs main's PNG: main seeded a vector address with an amount
//! request ("Requests 2.5 RTM for Coffee"); this shot carries a real mainnet address of
//! the scripted wallet (one network's addresses per scene) with no request.
//!
//! P6-W6a-F1: the registry order puts this scene on the YOUNG instance (before `lock`'s
//! relaunch), and `stage_home` waits for the services save to land before this pump —
//! so the receive command is queued after the settings round-trip completes, and no
//! fiat-price fetch (toggle persisted off by the services stage) can sit ahead of it on
//! the single command thread.
use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the receive screen (real generated address + QR) at `(width, height)` in
/// `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_home()?;
    let app = ctx.app()?;
    app.global::<rl_gui::Home>().invoke_receive_requested();
    // The address arrives via the VM result → the global (local work). The Core's
    // single command thread also serves the dead endpoint's connect retries, so the
    // wait carries the room of a couple of connect cycles.
    ctx.pump("receive address", 30, |v| {
        !app.global::<rl_gui::Receive>()
            .get_address_text()
            .is_empty()
            && v.route() == Screen::Receive
    })?;
    let addr = app
        .global::<rl_gui::Receive>()
        .get_address_text()
        .to_string();
    println!("receive: mainnet address {addr}");
    ctx.pump_ticks(10);
    ctx.draw(window, dark, width, height)
}
