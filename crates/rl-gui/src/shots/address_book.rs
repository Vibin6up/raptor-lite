//! Address book screen (`address-book` in the P5-T2 registry) — through the bootstrap
//! (P6-W6a, Fable 030).
//!
//! `ShotCtx::stage_home`, then the nav rail's AddressBook pick. An empty book (no
//! contacts — the list read fails offline), the form CLOSED so the (empty) list renders.
//!
//! Visible difference vs main's PNG: main seeded three contacts (incl. a name at the
//! 64-character maximum); the offline product shows the empty book.

use rl_gui::vm::router::Screen;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the address-book screen (empty book) at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.stage_home()?;
    ctx.rail(Screen::AddressBook)?;
    ctx.pump_ticks(20);
    ctx.draw(window, dark, width, height)
}
