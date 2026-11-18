//! Address book empty state (`address-book-empty` in the P6-W6b registry) — the
//! offline mainnet world.
//!
//! The offline world's book was never written by any scene (the regtest
//! `address-book` scene is where contacts are added), so this shows the book's
//! genuine empty state: the Add button row and no entries.
//!
//! Idempotent per scene re-render: rail navigation only (no data is produced).

use rl_gui::vm::router::Screen;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the empty address book (offline world) at `(width, height)` in `dark`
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
    ctx.rail(Screen::AddressBook)?;
    ctx.pump_ticks(20);
    ctx.draw(window, dark, width, height)
}
