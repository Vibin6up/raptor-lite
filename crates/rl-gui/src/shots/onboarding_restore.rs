//! Onboarding: restore wallet screen (`onboarding-restore` in the P5-T2 registry) —
//! through the bootstrap (P6-W6a, Fable 030).
//!
//! Reached by the welcome screen's Restore choice — through create, since onboarding is
//! one-way forward (`ShotCtx::stage_restore`). The shot is step 0 in the VM's defaults:
//! the name field empty, the mode and word-count chips at their defaults, the counter in
//! its resting line. No words (closed lane: nothing secret is rendered).
//!
//! Visible difference vs main's PNG: main hand-seeded a filled form (a name, "all 12
//! words valid", Private mode and the month list); the product's fresh step 0 shows
//! defaults only.

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the onboarding restore screen (step 0, defaults) at `(width, height)` in
/// `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_restore()?;
    ctx.draw(window, dark, width, height)
}
