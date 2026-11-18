//! Assets screen (`assets` in the P5-T2 registry) — the live regtest world
//! (P6-W6a-F1).
//!
//! The row comes from a real asset issued through the harness: create → mint →
//! send to the wallet's receive address → settle. The asset resolves as Verified
//! from its on-chain NewAsset payload (the badge shows it), so the product allows
//! sending it. The list shows the asset row (name, amount, badge, ranges line).
//!
//! Idempotent per scene re-render: the guard skips issuance when a row is
//! already present.
//!
//! Without a harness the runner prints `E2E-SKIP:` and this scene renders nothing.

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the assets list (regtest) at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_regtest()?;
    ctx.rt_assets()?;
    ctx.pump_ticks(10);
    ctx.draw(window, dark, width, height)
}
