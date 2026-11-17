//! Activity screen (`activity` in the P5-T2 registry) — through the bootstrap (P6-W6a,
//! Fable 030).
//!
//! `ShotCtx::stage_home`, then the nav rail's Activity pick (the product path a user
//! takes from Home). Offline, the history call fails fast and the screen settles on its
//! empty state — the legend under the title stays the first-sight explanation
//! (P5-V-F6).
//!
//! Visible difference vs main's PNG: main seeded mixed-status rows (the "Confirmed 3"
//! badge, a future row with its countdown, an asset row, enough rows to overflow a
//! 480x360 list); the offline product shows no rows.

use rl_gui::vm::router::Screen;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the activity screen (offline empty state) at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.stage_home()?;
    ctx.rail(Screen::Activity)?;
    ctx.pump_ticks(20);
    ctx.draw(window, dark, width, height)
}
