//! Onboarding: import keys screen (`onboarding-import` in the P5-T2 registry) — through
//! the bootstrap (P6-W6a, Fable 030).
//!
//! Reached by the welcome screen's Import choice — through create and restore, since
//! onboarding is one-way forward (`ShotCtx::stage_import`). The shot is step 0: the
//! name field empty, the source picker at its default. No WIF/xpub text (closed lane:
//! nothing secret is rendered).
//!
//! Visible difference vs main's PNG: main hand-seeded a filled name with a picked dump
//! path; the product shows the empty form.

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the onboarding import screen (step 0, initial state) at `(width, height)` in
/// `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_import()?;
    ctx.draw(window, dark, width, height)
}
