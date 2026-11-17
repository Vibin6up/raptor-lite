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
    ctx.stage_home()?;
    let app = ctx.app()?;
    app.global::<rl_gui::Home>().invoke_receive_requested();
    // The address arrives via the VM result → the global (local work: fast, bounded).
    ctx.pump("receive address", 20, |_| {
        !app.global::<rl_gui::Receive>()
            .get_address_text()
            .is_empty()
    })?;
    ctx.pump_ticks(10);
    ctx.draw(window, dark, width, height)
}
