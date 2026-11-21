//! Asset detail screen (`asset-detail` in the P5-T2 registry) — the live
//! regtest world (P6-W6a-F1).
//!
//! The detail opens through the product's own row click on the real asset (the
//! previous scene): the screen shows the asset's name, amount in its decimals,
//! the metadata status badge, and the send form (address + amount) below it.
//!
//! Idempotent per scene re-render: `rt_asset_select` is a no-op when the detail
//! is on screen (route AND state); when the route moved off it (an unrelated
//! send's confirm resets the router to Home — P5-FX-010) it re-rails through
//! the same row click.
//!
//! Without a harness the runner prints `E2E-SKIP:` and this scene renders nothing.

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the asset detail (regtest) at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_regtest()?;
    ctx.rt_asset_select()?;
    ctx.pump_ticks(10);
    ctx.draw(window, dark, width, height)
}
