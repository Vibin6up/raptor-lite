//! Onboarding: create wallet screen (`onboarding-create` in the P5-T2 registry) —
//! through the bootstrap (P6-W6a, Fable 030).
//!
//! Reached by the welcome screen's Create choice (`ShotCtx::stage_create`). The shot is
//! step 0 — the name + password form in its INITIAL state: no typed values (closed lane:
//! nothing secret is rendered), no strength hint (the fields are empty).
//!
//! Visible difference vs main's PNG: main hand-seeded the WORDS step with the BIP39
//! test-vector words; the product at this point in the flow shows the empty form before
//! any input (the words step appears only after the name + password pass).

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::rc::Rc;

/// Render the onboarding create screen (step 0, initial state) at `(width, height)` in
/// `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_create()?;
    ctx.draw(window, dark, width, height)
}
