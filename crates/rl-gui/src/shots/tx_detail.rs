//! Tx detail screen (`tx-detail` in the P5-T2 registry) — the live regtest world
//! (P6-W6a-F1).
//!
//! The detail opens through the product's own row click: Activity → first row →
//! its txid → the detail screen. The screen shows the fetched detail for a real
//! confirmed regtest tx (badge, amount, time, confirmations) — not the offline
//! "Not found" empty state W6a showed.
//!
//! Without a harness the runner prints `E2E-SKIP:` and this scene renders nothing.

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the tx detail (regtest) at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_regtest()?;
    // P6-X90: a row exists only once the wallet books the world's
    // funding (home's fixture) — ensure it first (idempotent when a
    // prior scene funded the world); otherwise "activity row" waits
    // for a row that never comes.
    ctx.rt_ensure_world_funded()?;
    ctx.rt_open_tx_detail()?;
    ctx.pump_ticks(20);
    ctx.draw(window, dark, width, height)
}
