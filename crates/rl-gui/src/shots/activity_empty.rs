//! Activity empty state (`activity-empty` in the P6-W6b registry) — the offline
//! mainnet world.
//!
//! The offline wallet has no peers and no history, so the Activity screen shows
//! its genuine empty state: the search chip row on top and the "No activity yet"
//! placeholder (no rows). No harness needed — the emptiness IS the offline
//! world's data.
//!
//! Idempotent per scene re-render: rail navigation only (no data is produced).

use rl_gui::vm::router::Screen;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the empty activity list (offline world) at `(width, height)` in `dark`
/// mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_home()?;
    ctx.rail(Screen::Activity)?;
    ctx.pump_ticks(20);
    ctx.draw(window, dark, width, height)
}
