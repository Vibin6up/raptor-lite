//! Onboarding: welcome screen (`onboarding-welcome` in the P5-T2 registry) — through
//! the bootstrap (P6-W6a, Fable 030).
//!
//! The product's fresh-launch route (P5-FX-001): a bootstrap on a never-opened data dir
//! lands here. The three choices (Create / Restore / Import) are in their initial state —
//! nothing seeded, nothing pre-filled.

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the onboarding welcome screen at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_welcome()?;
    ctx.draw(window, dark, width, height)
}
