//! Assets screen (`assets` in the P5-T2 registry) — through the bootstrap (P6-W6a,
//! Fable 030).
//!
//! `ShotCtx::stage_home`, then the nav rail's Assets pick. The asset registry read fails
//! offline: the list settles empty (no rows, no verified/unverified badges).
//!
//! Visible difference vs main's PNG: main seeded a verified fungible row (GAMMA), a
//! verified unique row (PFP with its ranges) and an unverified row with its "sending
//! disabled" badge; the offline product shows the empty list.

use rl_gui::vm::router::Screen;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the assets screen (empty list) at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.stage_home()?;
    ctx.rail(Screen::Assets)?;
    ctx.pump_ticks(20);
    ctx.draw(window, dark, width, height)
}
