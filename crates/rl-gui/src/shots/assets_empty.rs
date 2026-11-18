//! Assets empty state (`assets-empty` in the P6-W6b registry) — the offline
//! mainnet world.
//!
//! The offline wallet has never seen an asset: the Assets screen shows its
//! genuine empty state (no rows). No harness needed — the emptiness IS the
//! offline world's data (the regtest `assets` scene is where the SHOTS asset row
//! comes from).
//!
//! Idempotent per scene re-render: rail navigation only (no data is produced).

use rl_gui::vm::router::Screen;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the empty assets list (offline world) at `(width, height)` in `dark`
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
    ctx.rail(Screen::Assets)?;
    ctx.pump_ticks(20);
    ctx.draw(window, dark, width, height)
}
