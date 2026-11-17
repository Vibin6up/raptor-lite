//! Futures screen (`futures` in the P5-T2 registry) — through the bootstrap (P6-W6a,
//! Fable 030).
//!
//! `ShotCtx::stage_home`, then the nav rail's Futures pick. Offline, both sections settle
//! empty: the incoming list (no history) and the outgoing locks list (P6-FUT has landed —
//! the section EXISTS; a fresh offline wallet holds no locks, and no lock can be created
//! without a peer).
//!
//! Visible difference vs main's PNG: main seeded an incoming row and an outgoing row,
//! both mid-countdown; the offline product shows the two empty sections.

use rl_gui::vm::router::Screen;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the futures screen (both sections empty) at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.stage_home()?;
    ctx.rail(Screen::Futures)?;
    ctx.pump_ticks(20);
    ctx.draw(window, dark, width, height)
}
