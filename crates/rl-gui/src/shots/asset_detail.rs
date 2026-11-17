//! Asset detail screen (`asset-detail` in the P5-T2 registry) — through the bootstrap
//! (P6-W6a, Fable 030).
//!
//! `ShotCtx::stage_home`, the assets rail pick (the screen is reached from where a row
//! tap would be), then the detail route (13): nothing is selected (no assets exist
//! offline), so the screen shows its empty state.
//!
//! Visible difference vs main's PNG: main seeded a verified unique asset (PFP — the
//! count, the unit line, the decimals, the ranges, Send enabled, the IPFS preview in
//! its consent state); the offline product shows no selection.

use rl_gui::vm::router::Screen;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the asset detail screen (no selection) at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.stage_home()?;
    ctx.rail(Screen::Assets)?;
    ctx.pump_ticks(10);
    {
        let vm = ctx.vm()?;
        vm.lock()
            .unwrap_or_else(|p| p.into_inner())
            .navigate(Screen::AssetDetail);
    }
    ctx.pump("asset detail route", 10, |v| {
        v.route() == Screen::AssetDetail
    })?;
    ctx.pump_ticks(10);
    ctx.draw(window, dark, width, height)
}
