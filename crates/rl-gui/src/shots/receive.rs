//! Receive screen (`receive` in the P5-T2 registry) — through the bootstrap (P6-W6a,
//! Fable 030).
//!
//! `ShotCtx::stage_home`, back to Home (rail), then the home screen's Receive button
//! (`Core::receive_address` is LOCAL — it works offline): the product generates a real
//! receive address for the scripted wallet (mainnet), so the shot shows a real address,
//! its QR and the copy hint — the richest state the scripted world can show. The
//! amount/label request fields stay empty (nothing was requested). P6-V11: the address
//! list below holds five addresses (New address pressed until five rows show).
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
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::{ComponentHandle, Model};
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
    // P6-V11 (Fable 015): the address list shows five addresses — New address
    // until the list holds five rows (the scene renders at several sizes on one
    // wallet, so it tops up instead of always adding; five stays under the
    // 20-unused limit).
    let rows = || app.global::<rl_gui::Receive>().get_rows().row_count();
    ctx.pump("receive list", 30, |_| rows() > 0)?;
    while rows() < 5 {
        let before = rows();
        app.global::<rl_gui::Receive>()
            .invoke_new_address_requested();
        ctx.pump("new address row", 30, |v| {
            rows() > before && !v.receive().in_flight()
        })?;
    }
    ctx.pump_ticks(10);
    ctx.draw(window, dark, width, height)
}

/// The "can't make new addresses" box (the scripted wallet has words, so the
/// scene opens the box itself).
pub fn render_none(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    render(ctx, window, dark, width, height)?;
    let app = ctx.app()?.clone();
    let g = app.global::<rl_gui::Receive>();
    g.set_panel("none".into());
    ctx.pump_ticks(5);
    let out = ctx.draw(window, dark, width, height);
    g.set_panel("".into());
    out
}
